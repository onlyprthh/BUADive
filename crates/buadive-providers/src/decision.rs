use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedStep {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone)]
pub enum AgentDecision {
    /// Ambient speech. No assistant message, action, or history entry.
    #[cfg(target_os = "linux")]
    Ignore,
    Steps {
        thought: Option<String>,
        steps: Vec<PlannedStep>,
    },
    Done {
        thought: Option<String>,
        summary: String,
        /// It only confirms something the user can already see.
        quiet: bool,
    },
}

/// Total candidate bytes the brace-span recovery will JSON-parse.
/// Bounds pathological nesting to linear work; pure/fenced JSON is
/// parsed before this stage and is not budget-limited.
const MAX_SCAN_PARSE_BYTES: usize = 1024 * 1024;

/// Robustly extracts a JSON decision object from raw model output (handles fences, prose, and trailing braces).
pub fn extract_decision(raw: &str) -> Result<AgentDecision> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty model response"));
    }

    // 1. Direct JSON parse (unfenced)
    let unfenced = strip_outer_fence(trimmed);
    if let Ok(val) = serde_json::from_str::<Value>(unfenced) {
        match parse_decision_value(&val) {
            Parsed::Decision(dec) => return Ok(dec),
            // A plan-shaped object with a malformed step is a
            // partial plan: never fall through to extracting a
            // surviving inner step from it.
            Parsed::Invalid => return Err(invalid_plan()),
            Parsed::None => {}
        }
    }

    // 1b. Strict Dive 2 JSONL multi-record stream (one JSON object per line with `op`/`tool`/`done`/`thought`)
    if unfenced.contains('\n') {
        match parse_jsonl_decision(unfenced) {
            Parsed::Decision(dec) => return Ok(dec),
            Parsed::Invalid => return Err(invalid_plan()),
            Parsed::None => {}
        }
    }

    // Spans of plan-shaped-but-invalid objects found while scanning:
    // nothing inside one may be extracted as a standalone decision.
    let mut poison: Vec<(usize, usize)> = Vec::new();
    let poisoned = |poison: &[(usize, usize)], start: usize, end: usize| {
        poison.iter().any(|&(ps, pe)| start >= ps && end <= pe)
    };

    // 2. Scan fenced code blocks from the end. Offsets are tracked
    // during the scan: searching the whole input for each candidate
    // (to poison it) made many-fence output quadratic.
    let mut fence_candidates: Vec<(usize, &str)> = Vec::new();
    let mut rest = trimmed;
    let mut rest_offset = 0usize;
    while let Some(start) = rest.find("```") {
        let after = &rest[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after[body_start..];
        if let Some(end) = body.find("```") {
            let raw = &body[..end];
            let lead = raw.len() - raw.trim_start().len();
            let offset = rest_offset + start + 3 + body_start + lead;
            fence_candidates.push((offset, raw.trim()));
            rest_offset = offset + end + 3;
            rest = &body[end + 3..];
        } else {
            break;
        }
    }
    for (offset, cand) in fence_candidates.into_iter().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(cand) {
            match parse_decision_value(&val) {
                Parsed::Decision(dec) => return Ok(dec),
                Parsed::Invalid => poison.push((offset, offset + cand.len().saturating_sub(1))),
                Parsed::None => {}
            }
        }
    }

    // 3. Balanced-brace spans from ONE forward pass (string-aware),
    // tried last-outermost first, then in document order — the same
    // preference the old reverse+forward scans had, without their
    // quadratic rescans: many unmatched `{`, deep nesting, or long
    // backslash runs each used to rescan the tail per brace/quote.
    // Candidate parses share a total byte budget, so pathological
    // nesting cannot turn span recovery into O(n^2) JSON parsing;
    // a real decision is one object, far inside the budget (pure and
    // fenced JSON above are unbounded).
    let bytes = trimmed.as_bytes();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new(); // (start, end, depth)
    let mut stack: Vec<usize> = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_string {
            match b {
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => stack.push(i),
            b'}' => {
                if let Some(open) = stack.pop() {
                    spans.push((open, i, stack.len()));
                }
            }
            _ => {}
        }
    }
    // Skip placeholder `{"done":"..."}` stubs while scanning mixed prose+JSON so a real
    // `{"steps":[...]}` or `{"tool":"..."}` earlier in the output isn't shadowed!
    let mut fallback_placeholder: Option<AgentDecision> = None;
    let mut tried: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    let mut parse_budget = MAX_SCAN_PARSE_BYTES;
    let mut attempt = |start: usize,
                       end: usize,
                       poison: &mut Vec<(usize, usize)>,
                       fallback: &mut Option<AgentDecision>|
     -> Option<AgentDecision> {
        if end - start + 1 > parse_budget || poisoned(poison, start, end) {
            return None;
        }
        parse_budget -= end - start + 1;
        let val = serde_json::from_str::<Value>(&trimmed[start..=end]).ok()?;
        match parse_decision_value(&val) {
            Parsed::Decision(dec) => {
                if is_placeholder_decision(&dec) {
                    fallback.get_or_insert(dec);
                    None
                } else {
                    Some(dec)
                }
            }
            Parsed::Invalid => {
                poison.push((start, end));
                None
            }
            Parsed::None => None,
        }
    };
    // Last outermost object first (prose before/after JSON).
    let mut outermost: Vec<(usize, usize)> = spans
        .iter()
        .filter(|&&(_, _, depth)| depth == 0)
        .map(|&(start, end, _)| (start, end))
        .collect();
    outermost.sort_unstable_by_key(|&(_, end)| std::cmp::Reverse(end));
    for (start, end) in outermost {
        tried.insert((start, end));
        if let Some(dec) = attempt(start, end, &mut poison, &mut fallback_placeholder) {
            return Ok(dec);
        }
    }
    // Then every span in document order: recovers valid JSON inside
    // prose braces and when a model emits stray trailing `]}` or `}`.
    spans.sort_unstable_by_key(|&(start, _, _)| start);
    for (start, end, _) in spans {
        if !tried.insert((start, end)) {
            continue;
        }
        if let Some(dec) = attempt(start, end, &mut poison, &mut fallback_placeholder) {
            return Ok(dec);
        }
    }

    if let Some(ph) = fallback_placeholder {
        return Ok(ph);
    }

    // Never echo raw model output: it can carry a credential the
    // model repeated back, and this error reaches logs.
    Err(anyhow!(
        "could not parse JSON decision from model output ({} bytes)",
        trimmed.len()
    ))
}

fn is_placeholder_decision(dec: &AgentDecision) -> bool {
    match dec {
        #[cfg(target_os = "linux")]
        AgentDecision::Ignore => false,
        AgentDecision::Done { summary, .. } => matches!(summary.trim(), "" | "." | ".." | "..." | "…" | "<verified summary>"),
        AgentDecision::Steps { steps, .. } => steps.is_empty(),
    }
}

fn strip_outer_fence(s: &str) -> &str {
    let t = s.trim();
    if let Some(after) = t.strip_prefix("```") {
        let after = after
            .strip_prefix("json")
            .or_else(|| after.strip_prefix("JSON"))
            .unwrap_or(after);
        let after = after.trim_start_matches(['\r', '\n', ' ']);
        if let Some(inner) = after.strip_suffix("```") {
            return inner.trim();
        }
    }
    t
}

fn is_quiet(value: &Value) -> bool {
    value.get("quiet").and_then(|v| v.as_bool()) == Some(true)
}

/// A plan-shaped value with a malformed step is `Invalid`, distinct
/// from `None` (not a decision at all): Invalid must fail whole,
/// never degrade to executing the steps that did parse.
enum Parsed {
    Decision(AgentDecision),
    Invalid,
    None,
}

fn invalid_plan() -> anyhow::Error {
    anyhow!("model returned a malformed plan; no steps were executed")
}

fn parse_decision_value(val: &Value) -> Parsed {
    let Some(obj) = val.as_object() else {
        return Parsed::None;
    };
    #[cfg(target_os = "linux")]
    if obj.len() == 1 && obj.get("ignore").and_then(Value::as_bool) == Some(true) {
        return Parsed::Decision(AgentDecision::Ignore);
    }
    let thought = obj
        .get("thought")
        .or_else(|| obj.get("plan"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let quiet = is_quiet(val) || obj.get("args").is_some_and(is_quiet);

    // Batch multi-action steps: {"steps": [{"tool": "...", "args": {...}}, ...]}
    if let Some(raw_steps) = obj.get("steps").or_else(|| obj.get("actions")) {
        let Some(arr) = raw_steps.as_array() else {
            return Parsed::Invalid;
        };
        let mut steps = Vec::new();
        for item in arr {
            let Some(sobj) = item.as_object() else {
                return Parsed::Invalid;
            };
            match sobj.get("tool").and_then(|v| v.as_str()) {
                Some(tool) if !tool.trim().is_empty() => {
                    let mut args = sobj
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| Value::Object(Default::default()));
                    // The flag may sit beside the steps or the args instead of inside the args.
                    if tool.trim() == "done" && (quiet || is_quiet(item)) {
                        if let Some(args) = args.as_object_mut() {
                            args.insert("quiet".into(), Value::Bool(true));
                        }
                    }
                    steps.push(PlannedStep {
                        tool: tool.trim().to_string(),
                        args,
                    });
                }
                _ => return Parsed::Invalid,
            }
        }
        if !steps.is_empty() {
            if steps.len() == 1 && steps[0].tool == "done" {
                let summary = steps[0]
                    .args
                    .get("summary")
                    .or_else(|| steps[0].args.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Done")
                    .to_string();
                return Parsed::Decision(AgentDecision::Done { thought, summary, quiet: is_quiet(&steps[0].args) });
            }
            return Parsed::Decision(AgentDecision::Steps { thought, steps });
        }
    }

    // Single tool call: {"tool": "...", "args": {...}} or Dive 2 {"seq": 1, "op": "...", "args": {...}}
    if let Some(tool) = obj
        .get("tool")
        .or_else(|| obj.get("op"))
        .and_then(|v| v.as_str())
    {
        let tool = tool.trim();
        if tool.is_empty() {
            return Parsed::Invalid;
        }
        if tool == "done" || tool == "finish" {
            let summary = obj
                .get("args")
                .and_then(|a| a.get("summary").or_else(|| a.get("text")).or_else(|| a.get("message")))
                .or_else(|| obj.get("summary"))
                .or_else(|| obj.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("Task completed.")
                .to_string();
            return Parsed::Decision(AgentDecision::Done { thought, summary, quiet });
        }
        let args = obj
            .get("args")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        return Parsed::Decision(AgentDecision::Steps {
            thought,
            steps: vec![PlannedStep {
                tool: tool.to_string(),
                args,
            }],
        });
    }

    // Direct completion: {"done": "..."} or {"text": "..."}
    if let Some(summary) = obj
        .get("done")
        .or_else(|| obj.get("text"))
        .or_else(|| obj.get("summary"))
        .and_then(|v| v.as_str())
    {
        return Parsed::Decision(AgentDecision::Done {
            thought,
            summary: summary.trim().to_string(),
            quiet,
        });
    }

    // An empty plan is valid: the model may hold back until a half-spoken request is clear.
    if obj.get("steps").and_then(|v| v.as_array()).is_some_and(|a| a.is_empty()) {
        return Parsed::Decision(AgentDecision::Steps { thought, steps: Vec::new() });
    }

    Parsed::None
}

fn parse_jsonl_decision(raw: &str) -> Parsed {
    let mut thought: Option<String> = None;
    let mut steps: Vec<PlannedStep> = Vec::new();
    let mut saw_any_json_line = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            return Parsed::None;
        };
        let Some(obj) = val.as_object() else {
            return Parsed::None;
        };
        saw_any_json_line = true;
        if let Some(th) = obj
            .get("thought")
            .or_else(|| obj.get("plan"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            thought = Some(th.to_string());
        }
        let has_thought = obj.contains_key("thought") || obj.contains_key("plan");
        if let Some(op) = obj
            .get("op")
            .or_else(|| obj.get("tool"))
            .and_then(|v| v.as_str())
        {
            if op.trim().is_empty() {
                return Parsed::Invalid;
            }
            let tool = op.trim().to_string();
            let args = obj
                .get("args")
                .cloned()
                .unwrap_or_else(|| Value::Object(Default::default()));
            steps.push(PlannedStep { tool, args });
        } else if let Some(done) = obj.get("done").and_then(|v| v.as_str()) {
            steps.push(PlannedStep {
                tool: "done".into(),
                args: serde_json::json!({ "summary": done.trim(), "quiet": is_quiet(&val) }),
            });
        } else if !has_thought {
            // A record that is none of thought/op/done means the
            // stream is not the plan it claims to be; executing the
            // records around it would be a partial plan.
            return Parsed::Invalid;
        }
    }

    if !saw_any_json_line || steps.is_empty() {
        return Parsed::None;
    }
    if steps.len() == 1 && steps[0].tool == "done" {
        let summary = steps[0]
            .args
            .get("summary")
            .or_else(|| steps[0].args.get("text"))
            .and_then(|v| v.as_str())
            .unwrap_or("Done")
            .to_string();
        return Parsed::Decision(AgentDecision::Done { thought, summary, quiet: is_quiet(&steps[0].args) });
    }
    Parsed::Decision(AgentDecision::Steps { thought, steps })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_can_be_marked_as_already_visible() {
        for (raw, expected) in [
            (r#"{"quiet":true,"done":"Opened GitHub"}"#, true),
            (r#"{"tool":"done","args":{"quiet":true,"summary":"Opened GitHub"}}"#, true),
            (r#"{"steps":[{"tool":"done","args":{"quiet":true,"summary":"Opened GitHub"}}]}"#, true),
            (r#"{"done":"It is 42"}"#, false),
            (r#"{"quiet":false,"done":"It is 42"}"#, false),
        ] {
            assert!(matches!(extract_decision(raw).unwrap(), AgentDecision::Done { quiet, .. } if quiet == expected), "{raw}");
        }
        let batch = r#"{"quiet":true,"steps":[{"tool":"click","args":{"id":"e1"}},{"tool":"done","args":{"summary":"Paused"}}]}"#;
        let AgentDecision::Steps { steps, .. } = extract_decision(batch).unwrap() else { panic!() };
        assert_eq!(steps[1].args["quiet"], true);
        assert!(steps[0].args.get("quiet").is_none());
    }

    #[test]
    fn parses_single_batch_and_fenced_decisions() {
        let d1 = extract_decision(r#"{"tool":"open_url","args":{"url":"https://youtube.com"}}"#).unwrap();
        match d1 {
            AgentDecision::Steps { steps, .. } => {
                assert_eq!(steps.len(), 1);
                assert_eq!(steps[0].tool, "open_url");
            }
            _ => panic!("expected steps"),
        }

        let d2 = extract_decision(
            "Sure! Here is the next action:\n```json\n{\"thought\":\"open calc\",\"steps\":[{\"tool\":\"open_app\",\"args\":{\"app\":\"calc\"}}]}\n```",
        )
        .unwrap();
        match d2 {
            AgentDecision::Steps { thought, steps } => {
                assert_eq!(thought.as_deref(), Some("open calc"));
                assert_eq!(steps[0].tool, "open_app");
            }
            _ => panic!("expected steps"),
        }

        let d3 = extract_decision(r#"{"tool":"done","args":{"summary":"Computed 42"}}"#).unwrap();
        match d3 {
            AgentDecision::Done { summary, .. } => assert_eq!(summary, "Computed 42"),
            _ => panic!("expected done"),
        }

        // Recovers full batch even when a model appends stray trailing `]}`!
        let d4 = extract_decision(
            r#"{"steps":[{"tool":"click","args":{"name":"Pencil"}},{"tool":"click","args":{"x":1955,"y":376}}]}]}"#,
        )
        .unwrap();
        match d4 {
            AgentDecision::Steps { steps, .. } => assert_eq!(steps.len(), 2),
            _ => panic!("expected steps"),
        }

        // Parses strict Dive 2 multi-line JSONL records cleanly in sequence order
        let d5 = extract_decision(
            "{\"thought\":\"Listing apps\"}\n{\"seq\":1,\"op\":\"list_apps\",\"args\":{\"query\":\"calc\"}}\n{\"seq\":2,\"op\":\"done\",\"args\":{\"summary\":\"Listed\"}}\n",
        )
        .unwrap();
        match d5 {
            AgentDecision::Steps { thought, steps } => {
                assert_eq!(thought.as_deref(), Some("Listing apps"));
                assert_eq!(steps.len(), 2);
                assert_eq!(steps[0].tool, "list_apps");
                assert_eq!(steps[1].tool, "done");
            }
            _ => panic!("expected steps"),
        }
    }


    #[test]
    fn partial_plans_never_execute_as_complete() {
        // One malformed step used to be silently dropped, executing
        // the rest of the plan as if it were whole — and the brace
        // fallback would extract a lone inner step from a rejected
        // envelope. Every shape must fail whole.
        for raw in [
            r#"{"steps":[{"tool":"click","args":{}},{"args":{}}]}"#,
            r#"{"steps":[{"tool":"click","args":{}},"open_app"]}"#,
            r#"{"steps":[{"tool":"","args":{}}]}"#,
            r#"{"tool":"  ","args":{}}"#,
            "Plan:\n{\"steps\":[{\"tool\":\"click\",\"args\":{}},{\"args\":{}}]}",
            "{\"op\":\"click\",\"args\":{}}\n{\"mystery\":true}\n{\"op\":\"done\",\"args\":{\"summary\":\"x\"}}",
        ] {
            assert!(extract_decision(raw).is_err(), "{raw}");
        }
        // Parse errors must not echo raw model output (it can carry
        // an echoed credential) into logs.
        let err = extract_decision("not json nvapi-echoed-secret").unwrap_err();
        assert!(!format!("{err:#}").contains("echoed-secret"), "{err:#}");
    }

    #[test]
    fn pathological_brace_output_is_linear_not_quadratic() {
        // Many unmatched `{` used to rescan the tail per brace
        // (200k braces = ~2e10 steps); deep nesting and backslash
        // runs had the same shape in the reverse scan / candidate
        // parses. All must finish in well under a frame budget's
        // worth of retries — assert a generous bound old code
        // could not meet by orders of magnitude.
        for raw in [
            "{".repeat(200_000),
            "{".repeat(50_000) + &"}".repeat(50_000),
            "\\\"".repeat(50_000),
            "```json\n{bad}\n```\n".repeat(5_000),
        ] {
            let started = std::time::Instant::now();
            assert!(extract_decision(&raw).is_err());
            assert!(started.elapsed() < std::time::Duration::from_secs(2),
                "scan took {:?}", started.elapsed());
        }
        // Recovery semantics survive the linear scan: inner valid
        // object inside prose braces, and last object preferred.
        let inner = extract_decision(r#"note {see {"tool":"click","args":{"id":"e1"}}} end"#).unwrap();
        assert!(matches!(inner, AgentDecision::Steps { ref steps, .. } if steps[0].tool == "click"));
        let last = extract_decision(r#"{"tool":"click","args":{}} {"done":"finished"}"#).unwrap();
        assert!(matches!(last, AgentDecision::Done { ref summary, .. } if summary == "finished"));
    }

    #[test]
    fn empty_plan_is_valid_but_never_hides_a_real_one() {
        let waiting = r#"{"thought":"Waiting to hear which file you mean.","steps":[]}"#;
        assert!(matches!(extract_decision(waiting), Ok(AgentDecision::Steps { steps, .. }) if steps.is_empty()));
        let mixed = format!(r#"{{"tool":"inspect","args":{{}}}} {waiting}"#);
        assert!(matches!(extract_decision(&mixed), Ok(AgentDecision::Steps { steps, .. }) if steps.len() == 1));
        assert!(matches!(extract_decision(r#"{"steps":[],"done":"Hi"}"#), Ok(AgentDecision::Done { .. })));
        assert!(extract_decision(r#"{"steps":[{"args":{}}]}"#).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ignored_speech_has_no_reply_payload() {
    assert!(matches!(extract_decision(r#"{"ignore":true}"#), Ok(AgentDecision::Ignore)));
    assert!(extract_decision(r#"{"ignore":false}"#).is_err());
}
