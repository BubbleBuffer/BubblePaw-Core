use bubblepaw_core::{Refusal, RefusalKind, SessionBusy};
use serde_json::{Value, json};
use std::fmt;

/// One application error shared by JSON-RPC, CLI and HTTP adapters.
#[derive(Debug)]
pub struct HostError {
    pub message: String,
    pub status: u16,
    pub code: i32,
    /// The JSON-RPC error `data`, for the refusals that carry one.
    pub data: Option<Value>,
    source: Option<anyhow::Error>,
}
impl HostError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status,
            code: -32000,
            data: None,
            source: None,
        }
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(500, message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(503, message)
    }
    /// A refusal with a host-API-specific JSON-RPC code and HTTP status.
    pub fn coded(code: i32, status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status,
            code,
            data: None,
            source: None,
        }
    }
    pub fn denied(method: &str) -> Self {
        Self {
            message: format!("Host profile does not permit {method}"),
            status: 403,
            code: -32003,
            data: None,
            source: None,
        }
    }
    /// A tunnel caller named a workspace this host does not know: `-32003`,
    /// HTTP 403, with `data = {"workspace": "<path as given>"}`.
    pub fn unknown_workspace(path: &std::path::Path) -> Self {
        Self {
            message: format!(
                "the host does not know the workspace {}; a remote caller may open only a workspace an existing session uses or the host's default",
                path.display()
            ),
            status: 403,
            code: -32003,
            data: Some(json!({"workspace": path.display().to_string()})),
            source: None,
        }
    }
    /// The main model route has no usable provider: `-32004` and HTTP 409, with
    /// the message naming the config keys and host methods that fix it.
    pub fn no_provider(error: crate::no_provider::NoProviderConfigured) -> Self {
        Self {
            message: error.to_string(),
            status: 409,
            code: crate::no_provider::CODE,
            data: None,
            source: Some(error.into()),
        }
    }
    pub fn unknown(method: &str) -> Self {
        Self::new(400, format!("unknown method: {method}"))
    }
    pub fn rpc_code(&self) -> i32 {
        self.code
    }
    pub fn http_status(&self) -> u16 {
        self.status
    }
    pub fn into_inner(self) -> anyhow::Error {
        self.source.unwrap_or_else(|| anyhow::anyhow!(self.message))
    }
}
impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for HostError {}
impl From<anyhow::Error> for HostError {
    fn from(error: anyhow::Error) -> Self {
        let error = match error.downcast::<Self>() {
            Ok(error) => return error,
            Err(error) => error,
        };
        use crate::{context_reads::InvalidContextRead, session_control::WorkspaceMismatch};
        if let Some(missing) = error.downcast_ref::<crate::no_provider::NoProviderConfigured>() {
            return Self::no_provider(missing.clone());
        }
        if let Some(set) = error.downcast_ref::<crate::config_set::ConfigSetError>() {
            return Self {
                message: set.to_string(),
                status: set.status(),
                code: set.code(),
                data: set.key().map(|key| json!({ "key": key })),
                source: None,
            };
        }
        let text = error.to_string();
        let status = if let Some(error) =
            error.downcast_ref::<crate::question::ChildQuestionAnswerError>()
        {
            use crate::question::ChildQuestionAnswerError::*;
            match error {
                NotFound => 404,
                Conflict => 409,
                Invalid => 400,
                Internal(_) => 500,
            }
        } else if let Some(error) = error.downcast_ref::<crate::provider_setup::ApiError>() {
            error.0.as_u16()
        } else if error.downcast_ref::<WorkspaceMismatch>().is_some()
            || error
                .downcast_ref::<crate::session_scope::SessionLeaseBusy>()
                .is_some()
        {
            409
        } else if error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows))
        {
            404
        } else if error.downcast_ref::<InvalidContextRead>().is_some() {
            400
        } else if let Some(refusal) = error.downcast_ref::<Refusal>() {
            match refusal.kind() {
                RefusalKind::Conflict => 409,
                RefusalKind::NotFound => 404,
                RefusalKind::Invalid => 400,
            }
        } else if error.downcast_ref::<SessionBusy>().is_some() {
            409
        } else {
            500
        };
        Self {
            message: text,
            status,
            code: -32000,
            data: None,
            source: Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_kinds_map_to_statuses_even_with_context() {
        let cases = [
            (Refusal::conflict("refused"), 409),
            (Refusal::not_found("refused"), 404),
            (Refusal::invalid("refused"), 400),
        ];
        for (refusal, status) in cases {
            let direct = HostError::from(anyhow::Error::new(refusal.clone()));
            assert_eq!(
                (direct.http_status(), direct.message.as_str()),
                (status, "refused")
            );
            let wrapped = HostError::from(anyhow::Error::new(refusal).context("outer context"));
            assert_eq!(wrapped.http_status(), status);
        }
        let message = "Interactive approval is unavailable for model-free tool calls";
        let unrelated = HostError::from(anyhow::anyhow!(message));
        assert_eq!(unrelated.http_status(), 500);
        assert_eq!(unrelated.message, message);
    }
}
