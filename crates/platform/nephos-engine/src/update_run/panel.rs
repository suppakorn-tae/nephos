//! Panel step: hand the panel update to the updater, then resume the run when
//! the panel comes back as a new process of the target version.
//!
//! `steps.panel` is `{"state": "pending"|"handed_off"|"passed"|"failed",
//! "requested_at", "from", "detail"}`. `handed_off` is written before the
//! request, so a crash after the request is recoverable.

use std::time::Duration;

use nephos_store::updates::{UpdateRun, get_run};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::{
    Config, Error, STATE_GATEWAYS, STATE_PANEL, STATE_STOPPED, agents::locked, agents::unfinished,
    write,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const RESULT_TIMEOUT: time::Duration = time::Duration::minutes(15);
const NOT_CONFIGURED: &str = "updater not configured";

/// Client of the updater service (`NEPHOS_UPDATER_URL`, `NEPHOS_UPDATER_TOKEN_FILE`).
#[derive(Clone)]
pub struct Updater {
    url: Option<String>,
    token: Option<String>,
}

// The token is a secret: it is never printed.
impl std::fmt::Debug for Updater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updater")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// What the updater reports on `GET /v1/status`.
struct Status {
    state: String,
    version: Option<String>,
    reason: Option<String>,
}

impl Updater {
    /// Read the URL and the token file now. A missing URL, or a missing or
    /// empty token file, leaves the client unconfigured: the step fails closed.
    pub async fn from_env() -> Self {
        let url = std::env::var("NEPHOS_UPDATER_URL")
            .ok()
            .filter(|url| !url.trim().is_empty());
        let token = match std::env::var_os("NEPHOS_UPDATER_TOKEN_FILE") {
            Some(path) => tokio::fs::read_to_string(path).await.ok(),
            None => None,
        };
        Self::new(url, token)
    }

    /// A client for `url` with `token` (surrounding whitespace is trimmed).
    pub fn new(url: Option<String>, token: Option<String>) -> Self {
        Self {
            url: url.map(|url| url.trim().trim_end_matches('/').to_owned()),
            token: token
                .map(|token| token.trim().to_owned())
                .filter(|token| !token.is_empty()),
        }
    }

    fn target(&self) -> Result<(&str, &str), String> {
        match (self.url.as_deref(), self.token.as_deref()) {
            (Some(url), Some(token)) if !url.is_empty() => Ok((url, token)),
            _ => Err(NOT_CONFIGURED.to_owned()),
        }
    }

    fn client() -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("http client: {}", e.without_url()))
    }

    /// `POST /v1/update`: 202 (started) and 409 (already updating our request) are fine.
    async fn request(&self, version: &str) -> Result<(), String> {
        let (url, token) = self.target()?;
        let response = Self::client()?
            .post(format!("{url}/v1/update"))
            .bearer_auth(token)
            .json(&json!({"version": version}))
            .send()
            .await
            .map_err(|e| format!("updater unreachable: {}", e.without_url()))?;
        match response.status().as_u16() {
            202 | 409 => Ok(()),
            code => Err(format!("updater answered HTTP {code}")),
        }
    }

    /// `GET /v1/status`; `Ok(None)` when the updater cannot answer (it may be
    /// restarting the panel), which is not a failure.
    async fn status(&self) -> Result<Option<Status>, String> {
        let (url, token) = self.target()?;
        let client = Self::client()?;
        let Ok(response) = client
            .get(format!("{url}/v1/status"))
            .bearer_auth(token)
            .send()
            .await
        else {
            return Ok(None);
        };
        if !response.status().is_success() {
            return Ok(None);
        }
        let Ok(body) = response.json::<Value>().await else {
            return Ok(None);
        };
        let text = |key: &str| body[key].as_str().map(str::to_owned);
        Ok(text("state").map(|state| Status {
            state,
            version: text("version"),
            reason: text("reason"),
        }))
    }
}

/// One idempotent step for the unfinished run in state `panel`. Returns the
/// run as written, or `None` when nothing changed. Takes the same advisory lock
/// as the agents step.
pub async fn tick(
    pool: &PgPool,
    config: &Config,
    updater: &Updater,
    now: OffsetDateTime,
) -> Result<Option<UpdateRun>, Error> {
    locked(pool, async {
        let Some(run) = unfinished(pool).await? else {
            return Ok(None);
        };
        if run.state != STATE_PANEL {
            return Ok(None);
        }
        match run.steps["panel"]["state"].as_str().unwrap_or("pending") {
            "pending" => hand_off(pool, config, updater, run, now).await.map(Some),
            "handed_off" => wait(pool, config, updater, run, now).await,
            _ => Ok(None),
        }
    })
    .await
}

/// Reset a failed panel step to `pending` and resume the run.
pub async fn retry_panel(pool: &PgPool, run_id: Uuid) -> Result<UpdateRun, Error> {
    locked(pool, async {
        let run = get_run(pool, run_id).await?.ok_or(Error::Missing(run_id))?;
        if run.state != STATE_STOPPED
            || run.finished_at.is_some()
            || run.steps["panel"]["state"] != "failed"
        {
            return Err(Error::WrongState {
                id: run.id,
                state: run.state,
            });
        }
        let mut steps = run.steps.clone();
        steps["panel"] = json!({"state": "pending"});
        if let Some(map) = steps.as_object_mut() {
            map.remove("error");
        }
        write(pool, run.id, STATE_PANEL, &steps, None).await
    })
    .await
}

async fn hand_off(
    pool: &PgPool,
    config: &Config,
    updater: &Updater,
    run: UpdateRun,
    now: OffsetDateTime,
) -> Result<UpdateRun, Error> {
    if config.current_version == run.target_version {
        return pass(
            pool,
            run,
            format!("panel already runs {}", config.current_version),
        )
        .await;
    }
    let mut steps = run.steps.clone();
    steps["panel"] = json!({
        "state": "handed_off",
        "requested_at": now.format(&Rfc3339).map_err(|_| Error::Missing(run.id))?,
        "from": config.current_version,
        "detail": format!("asked the updater for {}", run.target_version),
    });
    // Written first: a crash after the request resumes from `handed_off`.
    let run = write(pool, run.id, STATE_PANEL, &steps, None).await?;
    match updater.request(&run.target_version).await {
        Ok(()) => Ok(run),
        Err(reason) => fail(pool, run, &reason).await,
    }
}

async fn wait(
    pool: &PgPool,
    config: &Config,
    updater: &Updater,
    run: UpdateRun,
    now: OffsetDateTime,
) -> Result<Option<UpdateRun>, Error> {
    if config.current_version == run.target_version {
        let detail = format!("panel running {}", run.target_version);
        return pass(pool, run, detail).await.map(Some);
    }
    match updater.status().await {
        Err(reason) => return fail(pool, run, &reason).await.map(Some),
        Ok(Some(status))
            if matches!(status.state.as_str(), "rolled_back" | "failed")
                && status.version.as_deref() == Some(run.target_version.as_str()) =>
        {
            let reason = status
                .reason
                .unwrap_or_else(|| "no reason given".to_owned());
            let reason = format!("updater {}: {reason}", status.state);
            return fail(pool, run, &reason).await.map(Some);
        }
        Ok(_) => {}
    }
    let requested = run.steps["panel"]["requested_at"]
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
    // An unreadable request time counts as expired: fail closed rather than wait forever.
    if requested.is_some_and(|at| now - at <= RESULT_TIMEOUT) {
        return Ok(None);
    }
    fail(pool, run, "no result within 15 minutes")
        .await
        .map(Some)
}

async fn pass(pool: &PgPool, run: UpdateRun, detail: String) -> Result<UpdateRun, Error> {
    let mut steps = run.steps.clone();
    steps["panel"]["state"] = json!("passed");
    steps["panel"]["detail"] = json!(detail);
    write(pool, run.id, STATE_GATEWAYS, &steps, None).await
}

async fn fail(pool: &PgPool, run: UpdateRun, reason: &str) -> Result<UpdateRun, Error> {
    let mut steps = run.steps.clone();
    if !steps["panel"].is_object() {
        steps["panel"] = json!({});
    }
    steps["panel"]["state"] = json!("failed");
    steps["panel"]["detail"] = json!(reason);
    steps["error"] = json!(format!("panel: {reason}"));
    write(pool, run.id, STATE_STOPPED, &steps, None).await
}
