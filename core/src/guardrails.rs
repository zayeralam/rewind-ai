use crate::models::RewindError;
use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct GuardrailPolicy {
    pub max_budget_usd: f64,
    pub blocked_patterns: Vec<String>,
    pub allowed_paths: Vec<String>,
}

impl GuardrailPolicy {
    pub fn evaluate_tool_call(
        &self,
        tool_name: &str,
        args_json: &str,
        current_spend_usd: f64,
    ) -> Result<(), RewindError> {
        if !self.max_budget_usd.is_finite()
            || self.max_budget_usd < 0.0
            || !current_spend_usd.is_finite()
            || current_spend_usd < 0.0
        {
            return Err(RewindError::InvalidCost);
        }
        if current_spend_usd >= self.max_budget_usd {
            return Err(RewindError::GuardrailDenied(
                "maximum budget has been reached".to_owned(),
            ));
        }

        for pattern in self
            .blocked_patterns
            .iter()
            .map(String::as_str)
            .chain(DANGEROUS_SHELL_PATTERNS.iter().copied())
        {
            if contains_ascii_case_insensitive(tool_name, pattern)
                || contains_ascii_case_insensitive(args_json, pattern)
            {
                return Err(RewindError::GuardrailDenied(format!(
                    "blocked command pattern: {pattern}"
                )));
            }
        }

        let arguments: Value = serde_json::from_str(args_json)?;
        check_paths(&arguments, None, &self.allowed_paths)?;
        Ok(())
    }
}

const DANGEROUS_SHELL_PATTERNS: &[&str] = &[
    "rm -rf",
    "rm -fr",
    "mkfs",
    "dd if=",
    ":(){",
    "shutdown",
    "reboot",
    "del /f",
    "remove-item -recurse",
    "remove-item -force",
    "format ",
];

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    !needle.is_empty()
        && haystack
            .as_bytes()
            .windows(needle.len())
            .any(|candidate| candidate.eq_ignore_ascii_case(needle))
}

fn check_paths(
    value: &Value,
    key: Option<&str>,
    allowed_paths: &[String],
) -> Result<(), RewindError> {
    match value {
        Value::Object(object) => {
            for (child_key, child_value) in object {
                check_paths(child_value, Some(child_key), allowed_paths)?;
            }
        }
        Value::Array(values) => {
            for child_value in values {
                check_paths(child_value, key, allowed_paths)?;
            }
        }
        Value::String(string) => {
            if string.split(['/', '\\']).any(|component| component == "..") {
                return Err(RewindError::GuardrailDenied(
                    "path traversal is not allowed".to_owned(),
                ));
            }
            if !allowed_paths.is_empty() && key.is_some_and(is_path_key) {
                let normalized = string.replace('\\', "/");
                let allowed = allowed_paths.iter().any(|path| {
                    let path = path.replace('\\', "/");
                    normalized == path
                        || normalized
                            .strip_prefix(&path)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                });
                if !allowed {
                    return Err(RewindError::GuardrailDenied(format!(
                        "path is outside the configured allow-list: {string}"
                    )));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn is_path_key(key: &str) -> bool {
    ["path", "file", "dir", "directory"]
        .iter()
        .any(|part| key.to_ascii_lowercase().contains(part))
}

#[cfg(test)]
mod tests {
    use super::GuardrailPolicy;
    use crate::models::RewindError;
    use std::error::Error;
    use std::time::Instant;

    fn policy() -> GuardrailPolicy {
        GuardrailPolicy {
            max_budget_usd: 2.0,
            blocked_patterns: vec!["dangerous_tool".to_owned()],
            allowed_paths: vec!["/workspace".to_owned()],
        }
    }

    #[test]
    fn rejects_budget_traversal_and_destructive_shell_patterns() {
        let policy = policy();
        assert!(matches!(
            policy.evaluate_tool_call("read_file", "{}", 2.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("read_file", r#"{"path":"/workspace/../secret"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("read_file", r#"{"path":".."}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("shell", r#"{"command":"RM -RF /tmp"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("dangerous_tool", "{}", 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
    }

    #[test]
    fn accepts_allow_listed_paths_and_rejects_other_paths() {
        let policy = policy();
        assert!(policy
            .evaluate_tool_call("read_file", r#"{"path":"/workspace/data.txt"}"#, 0.0)
            .is_ok());
        assert!(policy
            .evaluate_tool_call("read_file", r#"{"path":"/workspace-other/data.txt"}"#, 0.0)
            .is_err());
    }

    #[test]
    fn guardrail_evaluation_averages_under_100_microseconds() -> Result<(), Box<dyn Error>> {
        const ITERATIONS: u32 = 500;
        let policy = policy();
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            policy.evaluate_tool_call("read_file", r#"{"path":"/workspace/data.txt"}"#, 0.0)?;
        }
        let average_nanoseconds = start.elapsed().as_nanos() / u128::from(ITERATIONS);
        assert!(
            average_nanoseconds < 100_000,
            "average guardrail evaluation took {average_nanoseconds} ns"
        );
        Ok(())
    }
}
