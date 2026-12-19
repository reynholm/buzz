//! Translate negotiated Air v1 terminal failures into ordinary ACP errors.
use super::AcpError;
use serde::Deserialize;
use serde_json::Value;

/// Codex ACP reports this local launch failure as a warning before `end_turn`.
/// Match only the negotiated notification, in the session of the active prompt.
pub(super) fn codex_host_warning(msg: &Value, session_id: &str) -> Option<String> {
    if msg.get("id").is_some()
        || msg.pointer("/params/sessionId")?.as_str()? != session_id
        || msg.pointer("/params/update/sessionUpdate")?.as_str()? != "session_info_update"
    {
        return None;
    }
    let air = msg.pointer("/params/update/_meta/jetbrains/air")?;
    let failure = air.get("sessionFailure")?;
    if air.get("version")?.as_u64()? != 1
        || failure.get("category")?.as_str()? != "unknown"
        || failure.get("severity")?.as_str()? != "warning"
    {
        return None;
    }
    let title = failure.get("title")?.as_str()?;
    // Codex appends setup advice in CodeModeOnly. It is not part of the path.
    let diagnostic = title
        .split_once(". Code mode will fail closed;")
        .map_or(title, |(cause, _)| cause);
    let path = diagnostic
        .strip_prefix("Code Mode is unavailable because failed to spawn code-mode host ")?
        .strip_suffix(": host executable was not found")?;
    let executable = path.rsplit(['/', '\\']).next()?;
    if matches!(
        executable,
        "codex-code-mode-host" | "codex-code-mode-host.exe"
    ) {
        Some(diagnostic.chars().take(2048).collect())
    } else {
        None
    }
}

#[derive(Deserialize)]
struct Failure {
    category: String,
    severity: String,
    title: String,
    actions: Vec<String>,
}

impl Failure {
    /// Whether the failure is the provider's own rather than the session's:
    /// a sign-in, service, connection or limit failure (claude-agent-acp and
    /// codex-acp report auth, overload, provider errors, rate limits and
    /// exhausted quota this way) whose remedy is not a new session. A failure
    /// that offers a new session (an exhausted context or budget, an internal
    /// error) may come from the session itself, as may a `request` or
    /// `unknown` one.
    fn is_provider_side(&self) -> bool {
        matches!(
            self.category.as_str(),
            "access" | "service" | "connection" | "limit"
        ) && !self.actions.iter().any(|action| action == "new_session")
    }
}

pub(super) fn check_response(result: &serde_json::Value) -> Result<(), AcpError> {
    check_response_for_adapter(result, false)
}

pub(super) fn check_kimi_response(result: &serde_json::Value) -> Result<(), AcpError> {
    check_response_for_adapter(result, true)
}

fn check_response_for_adapter(result: &serde_json::Value, kimi: bool) -> Result<(), AcpError> {
    let Some(air) = result.pointer("/_meta/jetbrains/air") else {
        return Ok(());
    };
    let Some(failure) = air.get("sessionFailure") else {
        return Ok(());
    };
    if air.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        return Err(AcpError::Protocol(
            "unsupported session failure metadata version".into(),
        ));
    }
    let failure: Failure = serde_json::from_value(failure.clone())
        .map_err(|_| AcpError::Protocol("malformed session failure metadata".into()))?;
    match failure.severity.as_str() {
        "warning" => Ok(()),
        "error" if !failure.title.trim().is_empty() => {
            let auth_required = failure.category == "access"
                && failure.actions.iter().any(|action| action == "login");
            if kimi {
                return Err(AcpError::KimiFailure(
                    super::kimi_recovery::KimiFailure::from_session_failure(
                        failure.title.trim(),
                        auth_required,
                    ),
                ));
            }
            // Preserve useful provider context without allowing a large wire
            // payload to multiply into queue logs and retry-exhaustion notices.
            let title: String = failure.title.trim().chars().take(2048).collect();
            Err(AcpError::AgentError {
                code: if auth_required { -32000 } else { -32603 },
                message: if auth_required {
                    format!("Re-authenticate: {title}")
                } else {
                    title
                },
                provider_side: failure.is_provider_side(),
            })
        }
        _ => Err(AcpError::Protocol(
            "invalid session failure severity or title".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn response(failure: serde_json::Value) -> serde_json::Value {
        json!({"_meta": {"jetbrains": {"air": {"version": 1, "sessionFailure": failure}}}})
    }

    #[test]
    fn provider_failure_metadata_preserves_error_and_auth_class_on_every_platform() {
        for (category, actions, auth) in [
            ("connection", vec!["retry", "new_session"], false),
            ("service", vec!["retry"], false),
            ("access", vec!["login"], true),
        ] {
            let error = check_response(&response(json!({
                "category": category, "actions": actions,
                "severity": "error", "title": "connection interrupted"
            })))
            .unwrap_err();
            assert!(matches!(error, AcpError::AgentError { .. }));
            assert_eq!(crate::is_auth_error(&error), auth);
        }
    }

    #[test]
    fn provider_failure_metadata_marks_failures_that_say_nothing_about_the_session() {
        for (category, actions, provider_side) in [
            ("access", vec!["login"], true),
            ("service", vec!["retry"], true),
            ("limit", vec!["retry"], true),
            ("limit", vec![], true),
            ("connection", vec!["retry"], true),
            ("service", vec!["retry", "new_session"], false),
            ("limit", vec!["new_session"], false),
            ("request", vec![], false),
            ("unknown", vec![], false),
        ] {
            let error = check_response(&response(json!({
                "category": category, "actions": actions,
                "severity": "error", "title": "failed"
            })))
            .unwrap_err();
            assert!(
                matches!(error, AcpError::AgentError { provider_side: side, .. } if side == provider_side),
                "{category} {actions:?}: {error:?}"
            );
        }
    }

    #[test]
    fn codex_host_warning_requires_the_active_session_and_exact_warning() {
        let title = "Code Mode is unavailable because failed to spawn code-mode host /old package/bin/codex-code-mode-host: host executable was not found";
        let air = "/params/update/_meta/jetbrains/air";
        let failure = format!("{air}/sessionFailure");
        let msg = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "codex-session", "update": {
                "sessionUpdate": "session_info_update", "_meta": {"jetbrains": {"air": {
                    "version": 1, "sessionFailure": {"category": "unknown", "severity": "warning", "title": title}
                }}}
            }
        }});
        assert_eq!(
            codex_host_warning(&msg, "codex-session").as_deref(),
            Some(title)
        );
        assert!(codex_host_warning(&msg, "another-session").is_none());
        for (pointer, replacement) in [
            (
                "/params/update/sessionUpdate".into(),
                json!("agent_message_chunk"),
            ),
            (format!("{air}/version"), json!(2)),
            (format!("{failure}/category"), json!("service")),
            (format!("{failure}/severity"), json!("error")),
            (format!("{failure}/title"), json!("provider is unavailable")),
            (
                format!("{failure}/title"),
                json!(title.replace("codex-code-mode-host", "another-host")),
            ),
            (
                format!("{failure}/title"),
                json!(title.replace("host executable was not found", "host exited")),
            ),
        ] {
            let mut invalid = msg.clone();
            *invalid.pointer_mut(&pointer).unwrap() = replacement;
            assert!(
                codex_host_warning(&invalid, "codex-session").is_none(),
                "accepted {pointer}"
            );
        }
    }

    #[test]
    fn provider_failure_metadata_bounds_unicode_diagnostics() {
        let error = check_response(&response(json!({
            "category": "service", "actions": ["retry"],
            "severity": "error", "title": "\u{1f41d}".repeat(4096)
        })))
        .unwrap_err();
        let AcpError::AgentError { message, .. } = error else {
            panic!("expected provider error");
        };
        assert_eq!(message.chars().count(), 2048);
    }
}
