use crate::models::RewindError;
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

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

        let arguments: Value = serde_json::from_str(args_json)?;
        validate_argument_shape(&arguments)?;
        let built_in_patterns = dangerous_patterns();
        for pattern in &self.blocked_patterns {
            let regex = user_pattern(pattern)?;
            if regex.is_match(tool_name) || regex.is_match(args_json) {
                return Err(RewindError::GuardrailDenied(format!(
                    "blocked command pattern: {pattern}"
                )));
            }
        }
        if built_in_patterns
            .iter()
            .any(|pattern| pattern.is_match(tool_name) || matches_text(&arguments, pattern))
        {
            return Err(RewindError::GuardrailDenied(
                "dangerous command pattern detected".to_owned(),
            ));
        }
        check_paths(&arguments, None, &self.allowed_paths)?;
        Ok(())
    }
}

fn matches_text(value: &Value, pattern: &Regex) -> bool {
    match value {
        Value::String(text) => pattern.is_match(text),
        Value::Array(values) => values.iter().any(|value| matches_text(value, pattern)),
        Value::Object(object) => object.values().any(|value| matches_text(value, pattern)),
        _ => false,
    }
}

fn user_pattern(pattern: &str) -> Result<Regex, RewindError> {
    static PATTERNS: OnceLock<Mutex<HashMap<String, Regex>>> = OnceLock::new();
    let cache = PATTERNS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().map_err(|_| RewindError::Synchronization)?;
    if let Some(regex) = cache.get(pattern) {
        return Ok(regex.clone());
    }
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map_err(|error| {
            RewindError::GuardrailDenied(format!(
                "invalid blocked-command regex {pattern:?}: {error}"
            ))
        })?;
    cache.insert(pattern.to_owned(), regex.clone());
    Ok(regex)
}

fn dangerous_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)(?:^|[\s;&|])rm\s+(?:-[a-z]*[rR][a-z]*[fF]|-[a-z]*[fF][a-z]*[rR])(?:\s|$)",
            r"(?i)(?:^|[\s;&|])rm\s+(?:-r(?:ecursive)?\s+-f(?:orce)?|-f(?:orce)?\s+-r(?:ecursive)?)(?:\s|$)",
            r"(?i)(?:^|[\s;&|])(?:mkfs(?:\.[\w-]+)?|wipefs|shred|srm|diskpart)(?:\s|$)",
            r"(?i)(?:^|[\s;&|])dd\s+.*\bif\s*=",
            r":\s*\(\s*\)\s*\{\s*:\s*\|\s*:\s*&\s*\}",
            r"(?i)(?:^|[\s;&|])(?:shutdown|reboot|poweroff|halt|stop-computer)(?:\s|$)",
            r"(?i)(?:^|[\s;&|])(?:del|erase|remove-item|ri)\s+.*(?:/f|/s|/q|-force|-recurse|-recursive)",
            r"(?i)(?:^|[\s;&|])(?:rmdir|rd)\s+.*(?:/s|/q)",
            r"(?i)(?:^|[\s;&|])format(?:\.com)?\s+",
            r"(?i)(?:^|[\s;&|])find\s+.+\s+-delete(?:\s|$)",
            r"(?i)(?:^|[\s;&|])git\s+clean\s+-[a-z]*f[a-z]*d",
            r"(?:;|&&?|\|\|?|\$\(|`|\r|\n)",
            r"(?i)(?:^|[\s;&|])(?:curl|wget)\s+[^|;&\r\n]*\|\s*(?:sh|bash|zsh)",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("built-in command regex is valid"))
        .collect()
    })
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
            if string.contains('\0') || string.split(['/', '\\']).any(|component| component == "..")
            {
                return Err(RewindError::GuardrailDenied(
                    "null bytes and path traversal are not allowed".to_owned(),
                ));
            }
            if !allowed_paths.is_empty()
                && (key.is_some_and(is_path_key) || looks_like_path(string))
            {
                let candidate = canonicalize_path(string)?;
                let mut is_allowed = false;
                for allowed_path in allowed_paths {
                    let allowed = canonicalize_path(allowed_path)?;
                    if path_is_within(&candidate, &allowed) {
                        is_allowed = true;
                        break;
                    }
                }
                if !is_allowed {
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

fn validate_argument_shape(arguments: &Value) -> Result<(), RewindError> {
    let object = arguments.as_object().ok_or_else(|| {
        RewindError::GuardrailDenied("tool arguments must be a JSON object".to_owned())
    })?;
    if let Some(args) = object.get("args") {
        if !args.is_array() {
            return Err(RewindError::GuardrailDenied(
                "tool argument field 'args' must be a JSON array".to_owned(),
            ));
        }
    }
    if let Some(kwargs) = object.get("kwargs") {
        if !kwargs.is_object() {
            return Err(RewindError::GuardrailDenied(
                "tool argument field 'kwargs' must be a JSON object".to_owned(),
            ));
        }
    }
    Ok(())
}

fn looks_like_path(value: &str) -> bool {
    value.starts_with(['/', '\\', '.'])
        || value.contains('/')
        || value.contains('\\')
        || (value.len() >= 3
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'/' | b'\\'))
}

fn canonicalize_path(value: &str) -> Result<PathBuf, RewindError> {
    if value.contains('\0') {
        return Err(RewindError::GuardrailDenied(
            "paths must not contain null bytes".to_owned(),
        ));
    }
    let path = Path::new(value);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        || value.split(['/', '\\']).any(|component| component == "..")
    {
        return Err(RewindError::GuardrailDenied(
            "path traversal is not allowed".to_owned(),
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| RewindError::GuardrailDenied(error.to_string()))?
            .join(path)
    };

    let mut unresolved = Vec::new();
    let mut ancestor = absolute.as_path();
    let canonical_ancestor = loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                break std::fs::canonicalize(ancestor).map_err(|error| {
                    RewindError::GuardrailDenied(format!(
                        "cannot safely canonicalize path {value:?}: {error}"
                    ))
                })?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    RewindError::GuardrailDenied(format!(
                        "cannot safely canonicalize path: {value}"
                    ))
                })?;
                unresolved.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    RewindError::GuardrailDenied(format!(
                        "cannot safely canonicalize path: {value}"
                    ))
                })?;
            }
            Err(error) => {
                return Err(RewindError::GuardrailDenied(format!(
                    "cannot safely canonicalize path {value:?}: {error}"
                )))
            }
        }
    };
    let mut canonical = canonical_ancestor;
    for component in unresolved.iter().rev() {
        canonical.push(component);
    }
    Ok(canonical)
}

fn path_is_within(candidate: &Path, allowed: &Path) -> bool {
    #[cfg(windows)]
    {
        let candidate = candidate.to_string_lossy().replace('/', "\\");
        let allowed = allowed.to_string_lossy().replace('/', "\\");
        candidate.to_ascii_lowercase().starts_with(&format!(
            "{}\\",
            allowed.trim_end_matches('\\').to_ascii_lowercase()
        )) || candidate.eq_ignore_ascii_case(&allowed)
    }
    #[cfg(not(windows))]
    {
        candidate == allowed || candidate.starts_with(allowed)
    }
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
            policy.evaluate_tool_call(
                "read_file",
                r#"{"destination":"/workspace/../secret"}"#,
                0.0
            ),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("read_file", "{\"path\":\"/workspace\\u0000/secret\"}", 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("shell", r#"{"command":"RM -RF /tmp"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        let unrestricted_paths = GuardrailPolicy {
            allowed_paths: Vec::new(),
            ..policy.clone()
        };
        assert!(matches!(
            unrestricted_paths.evaluate_tool_call("shell", r#"{"command":"RM -RF /tmp"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            unrestricted_paths.evaluate_tool_call("shell", r#"{"command":"rm -r -f /tmp"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("shell", r#"{"command":"echo safe; rm -rf /tmp"}"#, 0.0),
            Err(RewindError::GuardrailDenied(_))
        ));
        assert!(matches!(
            policy.evaluate_tool_call("shell", r#"{"command":"echo $(whoami)"}"#, 0.0),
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
    fn validates_tool_argument_json_types_and_regex_syntax() {
        let policy = policy();
        assert!(policy
            .evaluate_tool_call("tool", r#"{"args":{},"kwargs":{}}"#, 0.0)
            .is_err());
        assert!(policy
            .evaluate_tool_call("tool", r#"{"args":[],"kwargs":[]}"#, 0.0)
            .is_err());
        let invalid_regex = GuardrailPolicy {
            blocked_patterns: vec!["[".to_owned()],
            ..policy
        };
        assert!(invalid_regex.evaluate_tool_call("tool", "{}", 0.0).is_err());
    }

    #[test]
    fn canonical_path_guardrails_average_under_one_millisecond() -> Result<(), Box<dyn Error>> {
        const ITERATIONS: u32 = 500;
        let allowed_path = std::env::temp_dir();
        let allowed_path = allowed_path.to_string_lossy().into_owned();
        let policy = GuardrailPolicy {
            max_budget_usd: 2.0,
            blocked_patterns: vec!["dangerous_tool".to_owned()],
            allowed_paths: vec![allowed_path.clone()],
        };
        let arguments = serde_json::json!({ "path": allowed_path }).to_string();
        let start = Instant::now();
        for _ in 0..ITERATIONS {
            policy.evaluate_tool_call("read_file", &arguments, 0.0)?;
        }
        let average_nanoseconds = start.elapsed().as_nanos() / u128::from(ITERATIONS);
        assert!(
            average_nanoseconds < 1_000_000,
            "average guardrail evaluation took {average_nanoseconds} ns"
        );
        Ok(())
    }
}
