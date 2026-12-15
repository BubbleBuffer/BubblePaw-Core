use super::{
    MAX_BODY,
    credentials::{ConsoleCredential, credential_from, safe_header, token_text},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use reqwest::Url;
use serde_json::{Value, json};
use std::{future::Future, io::Write, pin::Pin, sync::Arc, time::Duration as StdDuration};

pub const CONSOLE_URL: &str = "https://opencode.ai/console/";
const CLIENT_ID: &str = "opencode-cli";

/// Cloudflare rejects default library user agents. Send an honest one; never
/// imitate a browser or the opencode CLI.
pub fn user_agent() -> String {
    format!("bubblepaw/{}", env!("CARGO_PKG_VERSION"))
}

pub type Sleeper =
    Arc<dyn Fn(StdDuration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub fn tokio_sleeper() -> Sleeper {
    Arc::new(|delay| -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(delay))
    })
}

pub(super) enum Fetch {
    Ok(Value),
    Unauthorized,
    Failed,
}

#[derive(Debug, PartialEq)]
pub(super) enum RefreshError {
    SignedOut,
    Failed,
}

#[derive(Clone)]
pub struct ConsoleClient {
    base: Url,
    http: reqwest::Client,
}

impl ConsoleClient {
    pub fn new() -> Result<Self> {
        Self::with_base_url(CONSOLE_URL)
    }

    /// Tests point this at a local fake server.
    pub fn with_base_url(base: &str) -> Result<Self> {
        let base = if base.ends_with('/') {
            base.to_owned()
        } else {
            format!("{base}/")
        };
        Ok(Self {
            base: Url::parse(&base)?,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(StdDuration::from_secs(15))
                .user_agent(user_agent())
                .build()?,
        })
    }

    async fn body(mut response: reqwest::Response) -> Option<Value> {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > MAX_BODY {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).ok()
    }

    async fn post(&self, path: &str, body: &Value) -> Option<(u16, Value)> {
        let response = self
            .http
            .post(self.base.join(path).ok()?)
            .json(body)
            .send()
            .await
            .ok()?;
        let status = response.status().as_u16();
        Some((status, Self::body(response).await.unwrap_or(Value::Null)))
    }

    pub(super) async fn get(&self, path: &str, credential: &ConsoleCredential) -> Fetch {
        let Ok(url) = self.base.join(path) else {
            return Fetch::Failed;
        };
        let Ok(response) = self
            .http
            .get(url)
            .bearer_auth(&credential.access_token)
            .header("x-org-id", &credential.org_id)
            .send()
            .await
        else {
            return Fetch::Failed;
        };
        match response.status().as_u16() {
            401 => Fetch::Unauthorized,
            200..=299 => Self::body(response).await.map_or(Fetch::Failed, Fetch::Ok),
            _ => Fetch::Failed,
        }
    }

    pub(super) async fn refresh(
        &self,
        credential: &ConsoleCredential,
        now: DateTime<Utc>,
    ) -> Result<ConsoleCredential, RefreshError> {
        let (status, body) = self
            .post(
                "auth/device/token",
                &json!({"grant_type":"refresh_token","refresh_token":credential.refresh_token,"client_id":CLIENT_ID}),
            )
            .await
            .ok_or(RefreshError::Failed)?;
        if body["error"] == "invalid_grant" {
            return Err(RefreshError::SignedOut);
        }
        if !(200..300).contains(&status) {
            return Err(RefreshError::Failed);
        }
        credential_from(&body, now, Some(credential)).ok_or(RefreshError::Failed)
    }

    /// The opencode CLI's device flow. Prints only the verification URL and
    /// user code; the returned credential is for the caller to store.
    pub async fn device_login(
        &self,
        out: &mut dyn Write,
        sleep: &Sleeper,
    ) -> Result<ConsoleCredential> {
        let (status, code) = self
            .post(
                "auth/device/code",
                &json!({"client_id":CLIENT_ID,"supports_org_scope":true}),
            )
            .await
            .context("could not reach the OpenCode Console")?;
        ensure!(
            (200..300).contains(&status),
            "the OpenCode Console refused to start a login (HTTP {status})"
        );
        let device_code =
            token_text(&code["device_code"]).context("the OpenCode Console sent no device code")?;
        let user_code = code["user_code"]
            .as_str()
            .filter(|code| safe_header(code))
            .context("the OpenCode Console sent no user code")?;
        let verification = code["verification_uri_complete"]
            .as_str()
            .or_else(|| code["verification_uri"].as_str())
            .and_then(|link| self.base.join(link).ok())
            .filter(|link| matches!(link.scheme(), "https" | "http"))
            .context("the OpenCode Console sent no verification link")?;
        let mut interval = code["interval"]
            .as_u64()
            .filter(|seconds| (1..=60).contains(seconds))
            .unwrap_or(5);
        let lifetime = code["expires_in"].as_u64().filter(|seconds| *seconds > 0);
        writeln!(
            out,
            "Open {verification} and confirm the code {user_code}.\nWaiting for approval..."
        )?;
        out.flush()?;
        let expired = "the login code expired; run `bubblepaw login opencode` again";
        let mut waited = 0;
        loop {
            if lifetime.is_some_and(|lifetime| waited >= lifetime) {
                bail!(expired);
            }
            sleep(StdDuration::from_secs(interval)).await;
            waited += interval;
            let started = Utc::now();
            let Some((status, body)) = self
                .post(
                    "auth/device/token",
                    &json!({"grant_type":"urn:ietf:params:oauth:grant-type:device_code","device_code":device_code,"client_id":CLIENT_ID}),
                )
                .await
            else {
                bail!("lost contact with the OpenCode Console during login; run `bubblepaw login opencode` again");
            };
            if (200..300).contains(&status) {
                return credential_from(&body, started, None).context(
                    "the OpenCode Console sent an incomplete login (no token or organization)",
                );
            }
            match body["error"].as_str() {
                Some("authorization_pending") => {}
                Some("slow_down") => interval += 5,
                Some("expired_token") => bail!(expired),
                Some("access_denied") => bail!("the login was declined in the browser"),
                _ => bail!("the OpenCode Console rejected the login (HTTP {status})"),
            }
        }
    }
}
