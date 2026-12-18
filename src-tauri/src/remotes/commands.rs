use super::health::{HealthStore, RemoteHealth};
use super::providers::{self, AuthKind, ProviderDef};
use super::{ConnectionTest, RemoteForm, RemoteSummary, oauth, store};
use crate::error::{AppError, AppResult, ErrorKind};
use crate::rclone::Supervisor;
use crate::text;
use serde::Deserialize;
use std::collections::BTreeMap;
use tauri::{AppHandle, Emitter, State};

/// Emitted with the sign-in URL while a browser sign-in is waiting.
pub const SIGN_IN_URL_EVENT: &str = "wizard://sign-in-url";
/// Emitted with a `SignInQuestion` when the sign-in needs an answer from the person.
pub const SIGN_IN_QUESTION_EVENT: &str = "wizard://sign-in-question";

/// Emitted with a `SignInStep` as the sign-in moves on (for the wizard's status line).
pub const SIGN_IN_STEP_EVENT: &str = "wizard://sign-in-step";

/// Sends sign-in progress to the wizard as events and keeps the record for diagnostics.
struct WizardEvents<'a>(&'a AppHandle, &'a oauth::SignInSessions);

impl oauth::SignInUi for WizardEvents<'_> {
    fn show_url(&self, url: &str) {
        let _ = self.0.emit(SIGN_IN_URL_EVENT, url);
    }
    fn ask(&self, question: &oauth::SignInQuestion) {
        let _ = self.0.emit(SIGN_IN_QUESTION_EVENT, question);
    }
    fn progress(&self, step: oauth::SignInStep) {
        self.1.record_step(&step.describe());
        let _ = self.0.emit(SIGN_IN_STEP_EVENT, &step);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewRemote {
    pub provider_id: String,
    pub name: String,
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteUpdate {
    #[serde(default)]
    pub values: BTreeMap<String, String>,
}

fn summary(
    provider: &ProviderDef,
    name: &str,
    values: &std::collections::BTreeMap<String, String>,
) -> RemoteSummary {
    RemoteSummary {
        name: name.to_owned(),
        rclone_type: provider.rclone_type.to_owned(),
        provider_id: Some(provider.id.to_owned()),
        provider_title: provider.title.to_owned(),
        health: RemoteHealth::Unknown,
        start_path: providers::start_path(provider, values),
    }
}

fn credentials_provider(id: &str) -> AppResult<&'static ProviderDef> {
    let provider = providers::find(id).ok_or_else(|| AppError::invalid(text::UNKNOWN_SERVICE))?;
    if provider.auth != AuthKind::Credentials {
        return Err(AppError::invalid(text::SERVICE_USES_BROWSER));
    }
    Ok(provider)
}

async fn ensure_name_free(client: &crate::rclone::RcClient, name: &str) -> AppResult<()> {
    if store::exists(client, name).await? {
        return Err(AppError::invalid(text::name_taken(name)));
    }
    Ok(())
}

#[tauri::command]
pub fn list_providers() -> &'static [ProviderDef] {
    providers::all()
}

#[tauri::command]
pub async fn list_remotes(
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<Vec<RemoteSummary>> {
    let client = supervisor.client()?;
    let mut remotes = store::list(&client).await?;
    for remote in &mut remotes {
        remote.health = health.get(&remote.name);
    }
    Ok(remotes)
}

#[tauri::command]
pub async fn get_remote_form(
    name: String,
    supervisor: State<'_, Supervisor>,
) -> AppResult<RemoteForm> {
    store::form(&supervisor.client()?, &name).await
}

#[tauri::command]
pub async fn create_remote(
    request: NewRemote,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<RemoteSummary> {
    let provider = credentials_provider(&request.provider_id)?;
    let name = providers::validate_remote_name(&request.name)?;
    let params = providers::build_parameters(provider, &request.values, None)?;
    let client = supervisor.client()?;
    ensure_name_free(&client, &name).await?;
    store::create(&client, &name, provider.rclone_type, &params).await?;
    health.forget(&name);
    Ok(summary(provider, &name, &params))
}

/// Runs rclone's browser sign-in for a Google Drive, OneDrive or Dropbox remote.
/// Returns when sign-in completes. Emits `wizard://sign-in-url` with the URL to open and
/// `wizard://sign-in-question` when a follow-up question needs an answer
/// (see `answer_sign_in_question`). Only one sign-in runs at a time.
#[tauri::command]
pub async fn start_browser_sign_in(
    request: NewRemote,
    app: AppHandle,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
    sessions: State<'_, oauth::SignInSessions>,
) -> AppResult<RemoteSummary> {
    let (_session, controls) = sessions.begin()?;
    let provider = providers::find(&request.provider_id)
        .ok_or_else(|| AppError::invalid(text::UNKNOWN_SERVICE))?;
    if provider.auth != AuthKind::Browser {
        return Err(AppError::invalid(text::SERVICE_USES_CREDENTIALS));
    }
    let name = providers::validate_remote_name(&request.name)?;
    let params = providers::build_parameters(provider, &request.values, None)?;
    let client = supervisor.client()?;
    ensure_name_free(&client, &name).await?;
    sessions.record_start(provider.rclone_type);
    let outcome = oauth::run(
        &client,
        &WizardEvents(&app, &sessions),
        oauth::SignInRequest {
            name: &name,
            rclone_type: provider.rclone_type,
            params: &params,
            timeout: oauth::SIGN_IN_TIMEOUT,
            setup_step_limit: oauth::SETUP_STEP_LIMIT,
        },
        controls,
    )
    .await;
    match &outcome {
        Ok(()) => sessions.record_outcome("finished"),
        Err(err) => sessions.record_outcome(&match &err.details {
            Some(details) => format!("{} ({details})", err.message),
            None => err.message.clone(),
        }),
    }
    outcome?;
    health.forget(&name);
    Ok(summary(provider, &name, &std::collections::BTreeMap::new()))
}

/// A plain-text report of the last sign-in attempt, for bug reports. Holds no tokens, links,
/// answers or file names; the person sees it before copying.
#[tauri::command]
pub async fn sign_in_diagnostics(
    supervisor: State<'_, Supervisor>,
    sessions: State<'_, oauth::SignInSessions>,
    paths: State<'_, crate::paths::AppPaths>,
    app: AppHandle,
) -> AppResult<String> {
    let client = supervisor.client().ok();
    Ok(super::diagnostics::report(
        &app.package_info().version.to_string(),
        client.as_ref(),
        sessions.last_attempt(),
        &paths.rclone_log(),
    )
    .await)
}

/// Passes the person's answer to the question the sign-in is waiting on.
#[tauri::command]
pub fn answer_sign_in_question(
    answer: String,
    sessions: State<'_, oauth::SignInSessions>,
) -> AppResult<()> {
    sessions.answer(answer)
}

#[tauri::command]
pub async fn cancel_browser_sign_in(
    supervisor: State<'_, Supervisor>,
    sessions: State<'_, oauth::SignInSessions>,
) -> AppResult<()> {
    let running = sessions.cancel();
    let stopped = oauth::cancel(&supervisor.client()?).await;
    if running { Ok(()) } else { stopped }
}

#[tauri::command]
pub async fn update_remote(
    name: String,
    update: RemoteUpdate,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<()> {
    let client = supervisor.client()?;
    let form = store::form(&client, &name).await?;
    let provider = providers::find(&form.provider_id)
        .ok_or_else(|| AppError::new(ErrorKind::Unsupported, text::UNKNOWN_SERVICE))?;
    let params = providers::build_parameters(provider, &update.values, Some(&form.saved_secrets))?;
    store::update(&client, &name, &params).await?;
    health.forget(&name);
    Ok(())
}

#[tauri::command]
pub async fn rename_remote(
    name: String,
    new_name: String,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<String> {
    let new_name = providers::validate_remote_name(&new_name)?;
    if new_name == name {
        return Ok(name);
    }
    let client = supervisor.client()?;
    ensure_name_free(&client, &new_name).await?;
    store::rename(&client, &name, &new_name).await?;
    health.rename(&name, &new_name);
    Ok(new_name)
}

#[tauri::command]
pub async fn delete_remote(
    name: String,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<()> {
    store::delete(&supervisor.client()?, &name).await?;
    health.forget(&name);
    Ok(())
}

#[tauri::command]
pub async fn test_remote(
    name: String,
    supervisor: State<'_, Supervisor>,
    health: State<'_, HealthStore>,
) -> AppResult<ConnectionTest> {
    let result = store::test(&supervisor.client()?, &name).await?;
    health.set(
        &name,
        if result.ok {
            RemoteHealth::Ok
        } else {
            RemoteHealth::Failed {
                message: result.message.clone(),
            }
        },
    );
    Ok(result)
}
