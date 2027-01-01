//! Browser sign-in through rclone's non-interactive config flow.
//!
//! `config/create` with `opt.nonInteractive` never blocks on a question. Each call either
//! finishes (empty `State`) or returns the next question as `{ State, Option, Error }`. Orbit
//! answers by calling `config/create` again with the same name, type and parameters plus
//! `opt: { continue: true, state, result }`. Checked against rclone 1.75.1 and 1.76.1.
//!
//! The browser step is one of those questions: answering `config_is_local = true` makes rclone
//! start its callback server on 127.0.0.1:53682, and that call does not return until the browser
//! comes back. While it waits, `config/oauthstatus` reports the sign-in URL and
//! `config/oauthstop` makes the call fail.
//!
//! Some services ask more after the browser step. OneDrive asks what to connect (your own
//! OneDrive or a SharePoint site) and which drive to use. Those questions go to the wizard;
//! questions with a safe answer are answered here.

use super::store;
use crate::error::{AppError, AppResult, ErrorKind};
use crate::rclone::RcClient;
use crate::text;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Generous limit for a person to find their account, approve access and answer the questions.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const URL_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Far more than any service asks. Stops a loop if rclone keeps asking the same thing.
const MAX_STEPS: usize = 40;
/// Once the browser has come back, each remaining step is quick (a few web requests). If one takes
/// longer than this, report it instead of leaving the person on a waiting screen.
pub const SETUP_STEP_LIMIT: Duration = Duration::from_secs(2 * 60);
/// rclone's setup-only setting that stops it opening the browser itself.
const NO_BROWSER_KEY: &str = "config_auth_no_browser";

// ---------------------------------------------------------------------------------------------
// What rclone sends

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ConfigOut {
    #[serde(default)]
    state: String,
    #[serde(default)]
    option: Option<RcOption>,
    #[serde(default)]
    error: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RcOption {
    name: String,
    #[serde(default)]
    default_str: String,
    #[serde(default)]
    examples: Option<Vec<RcExample>>,
    #[serde(default)]
    required: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RcExample {
    value: String,
    #[serde(default)]
    help: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OauthStatus {
    status: String,
    auth_url: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// What the wizard sees

/// A question the wizard shows during sign-in. `field` has the same shape as a provider field,
/// so the wizard draws it with the usual form input.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInQuestion {
    pub field: QuestionField,
    /// Plain-language note when the last answer did not work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem_details: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionField {
    pub key: String,
    pub label: String,
    pub help: String,
    pub kind: QuestionKind,
    pub required: bool,
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum QuestionKind {
    Text,
    Choice { options: Vec<QuestionChoice> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QuestionChoice {
    pub value: String,
    pub label: String,
}

// ---------------------------------------------------------------------------------------------
// Deciding who answers

#[derive(Debug, PartialEq)]
enum Step {
    Answer(String),
    Ask(SignInQuestion),
}

/// Services whose wizard asks follow-up questions after the browser step.
pub fn asks_questions(rclone_type: &str) -> bool {
    rclone_type == "onedrive"
}

/// OneDrive's "what to connect" choices that make sense without technical knowledge. The
/// advanced ones (drive ID, site ID, server path) are left out.
const ONEDRIVE_TYPES: &[(&str, &str)] = &[
    ("onedrive", text::Q_TYPE_ONEDRIVE),
    ("sharepoint", text::Q_TYPE_SHAREPOINT_ROOT),
    ("url", text::Q_TYPE_SHAREPOINT_URL),
    ("search", text::Q_TYPE_SHAREPOINT_SEARCH),
];

fn decide(asks: bool, option: &RcOption, error: &str) -> AppResult<Step> {
    // Same answers for every service. These keep the flow identical to Orbit's earlier,
    // interactive sign-in: use the browser, keep rclone's shared Google client, accept the drive
    // rclone found.
    let fixed = match option.name.as_str() {
        "config_is_local" | "config_shared_client_id" | "config_drive_ok" => Some("true"),
        _ => None,
    };
    if let Some(answer) = fixed {
        if error.is_empty() {
            return Ok(Step::Answer(answer.to_owned()));
        }
        return Err(failed(format!("{}: {error}", option.name)));
    }

    let has_default = !option.default_str.is_empty() || !option.required;
    if !asks {
        // Google Drive and Dropbox: take rclone's default, as the interactive flow did.
        return if has_default && error.is_empty() {
            Ok(Step::Answer(option.default_str.clone()))
        } else if !error.is_empty() {
            Err(failed(error.to_owned()))
        } else {
            Err(failed(format!("unexpected question {}", option.name)))
        };
    }

    let examples = option.examples.clone().unwrap_or_default();
    let field = match option.name.as_str() {
        "config_type" => {
            let options = ONEDRIVE_TYPES
                .iter()
                .filter(|(value, _)| examples.iter().any(|e| e.value == *value))
                .map(|(value, label)| QuestionChoice {
                    value: (*value).to_owned(),
                    label: (*label).to_owned(),
                })
                .collect::<Vec<_>>();
            if options.is_empty() {
                return Err(failed("config_type offered no known choices".to_owned()));
            }
            let default = options
                .iter()
                .find(|c| c.value == option.default_str)
                .unwrap_or(&options[0])
                .value
                .clone();
            choice_field(
                option,
                text::Q_TYPE_LABEL,
                text::Q_TYPE_HELP,
                options,
                default,
            )
        }
        "config_driveid" | "config_site" => {
            // One drive (the usual case for a personal account): nothing to choose.
            if examples.len() <= 1 && error.is_empty() && has_default {
                return Ok(Step::Answer(option.default_str.clone()));
            }
            let (label, help) = if option.name == "config_driveid" {
                (text::Q_DRIVE_LABEL, text::Q_DRIVE_HELP)
            } else {
                (text::Q_SITE_LABEL, text::Q_SITE_HELP)
            };
            let options = examples
                .iter()
                .map(|e| QuestionChoice {
                    value: e.value.clone(),
                    // rclone puts the drive or site name on the first line.
                    label: e.help.lines().next().unwrap_or(&e.value).to_owned(),
                })
                .collect::<Vec<_>>();
            if options.is_empty() {
                return Err(failed(format!("{} offered no choices", option.name)));
            }
            let default = if option.default_str.is_empty() {
                options[0].value.clone()
            } else {
                option.default_str.clone()
            };
            choice_field(option, label, help, options, default)
        }
        "config_site_url" => text_field(option, text::Q_SITE_URL_LABEL, text::Q_SITE_URL_HELP),
        "config_search_term" => text_field(option, text::Q_SEARCH_LABEL, text::Q_SEARCH_HELP),
        "config_driveid_fixed" => text_field(option, text::Q_DRIVE_ID_LABEL, ""),
        "config_siteid" => text_field(option, text::Q_SITE_ID_LABEL, ""),
        "config_sharepoint_url" => text_field(option, text::Q_SITE_PATH_LABEL, ""),
        _ if has_default && error.is_empty() => {
            return Ok(Step::Answer(option.default_str.clone()));
        }
        _ if !error.is_empty() => return Err(failed(error.to_owned())),
        _ => return Err(failed(format!("unexpected question {}", option.name))),
    };

    let (problem, problem_details) = if error.is_empty() {
        (None, None)
    } else {
        (
            Some(text::SIGN_IN_ANSWER_DID_NOT_WORK.to_owned()),
            Some(error.to_owned()),
        )
    };
    Ok(Step::Ask(SignInQuestion {
        field,
        problem,
        problem_details,
    }))
}

fn choice_field(
    option: &RcOption,
    label: &str,
    help: &str,
    options: Vec<QuestionChoice>,
    default: String,
) -> QuestionField {
    QuestionField {
        key: option.name.clone(),
        label: label.to_owned(),
        help: help.to_owned(),
        kind: QuestionKind::Choice { options },
        required: true,
        default: Some(default),
    }
}

fn text_field(option: &RcOption, label: &str, help: &str) -> QuestionField {
    QuestionField {
        key: option.name.clone(),
        label: label.to_owned(),
        help: help.to_owned(),
        kind: QuestionKind::Text,
        required: option.required,
        default: (!option.default_str.is_empty()).then(|| option.default_str.clone()),
    }
}

fn failed(details: String) -> AppError {
    let message = if is_rate_limited(&details) {
        text::SIGN_IN_RATE_LIMITED
    } else {
        text::SIGN_IN_FAILED
    };
    AppError::new(ErrorKind::Rclone, message).with_details(details)
}

/// Google (and sometimes Microsoft) refuse sign-ins when the shared rclone sign-in app is used
/// too much. The error text varies; these are the forms seen in the wild.
fn is_rate_limited(details: &str) -> bool {
    let lower = details.to_ascii_lowercase();
    [
        "rate_limit_exceeded",
        "ratelimitexceeded",
        "rate limit exceeded",
        "userratelimitexceeded",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn stalled() -> AppError {
    AppError::new(ErrorKind::Rclone, text::SIGN_IN_SETUP_STALLED)
}

fn cancelled() -> AppError {
    AppError::new(ErrorKind::Cancelled, text::SIGN_IN_CANCELLED)
}

fn timed_out() -> AppError {
    AppError::new(ErrorKind::Rclone, text::SIGN_IN_TIMED_OUT)
}

// ---------------------------------------------------------------------------------------------
// The flow

/// The engine calls the flow needs. `RcClient` is the real one; tests use a script.
pub trait SignInEngine: Sync {
    fn create(
        &self,
        body: &Value,
        timeout: Duration,
    ) -> impl Future<Output = AppResult<Value>> + Send;
    fn sign_in_url(&self) -> impl Future<Output = Option<String>> + Send;
    fn stop_browser_wait(&self) -> impl Future<Output = ()> + Send;
    fn discard_stub(&self, name: &str) -> impl Future<Output = ()> + Send;
}

impl SignInEngine for RcClient {
    async fn create(&self, body: &Value, timeout: Duration) -> AppResult<Value> {
        self.call_value_with_timeout("config/create", body, timeout)
            .await
    }

    async fn sign_in_url(&self) -> Option<String> {
        let status: OauthStatus = self.call("config/oauthstatus", &json!({})).await.ok()?;
        if status.status == "running" {
            status.auth_url
        } else {
            None
        }
    }

    async fn stop_browser_wait(&self) {
        let _ = cancel(self).await;
    }

    async fn discard_stub(&self, name: &str) {
        // rclone writes the section on the first call, so a sign-in that does not finish leaves
        // an empty entry behind. The name was free before we started, so remove it.
        if store::exists(self, name).await.unwrap_or(false) {
            let _ = store::delete(self, name).await;
        }
    }
}

/// Where the flow reports to: the wizard, through events.
pub trait SignInUi {
    fn show_url(&self, url: &str);
    fn ask(&self, question: &SignInQuestion);
    /// A step reached, for the wizard's status line and for diagnostics. Never holds secrets.
    fn progress(&self, _step: SignInStep) {}
}

/// Steps of a sign-in, in the order they normally happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "step", content = "key", rename_all = "camelCase")]
pub enum SignInStep {
    /// The sign-in page is open; waiting for the browser to come back.
    WaitingForBrowser,
    /// The browser came back; rclone is finishing the setup.
    FinishingSetup,
    /// A question went to the person (its key, such as `config_type`).
    Asked(String),
    /// The person answered.
    Answered(String),
    /// Orbit answered a question itself.
    AnsweredAutomatically(String),
    Done,
}

impl SignInStep {
    /// Plain description for diagnostics.
    pub fn describe(&self) -> String {
        match self {
            Self::WaitingForBrowser => "waiting for the browser sign-in".to_owned(),
            Self::FinishingSetup => "browser sign-in finished; finishing setup".to_owned(),
            Self::Asked(key) => format!("asked the person: {key}"),
            Self::Answered(key) => format!("person answered: {key}"),
            Self::AnsweredAutomatically(key) => format!("answered automatically: {key}"),
            Self::Done => "done".to_owned(),
        }
    }
}

/// Answers typed in the wizard, and the cancel signal.
pub struct Controls {
    pub answers: mpsc::Receiver<String>,
    pub cancel: watch::Receiver<bool>,
}

pub struct SignInRequest<'a> {
    pub name: &'a str,
    pub rclone_type: &'a str,
    pub params: &'a BTreeMap<String, String>,
    /// The whole sign-in, including the time the person spends in the browser.
    pub timeout: Duration,
    /// Each step after the browser comes back (normally `SETUP_STEP_LIMIT`).
    pub setup_step_limit: Duration,
}

/// Runs the whole sign-in. On any failure, cancel or timeout the half-made entry is removed.
pub async fn run<E: SignInEngine, U: SignInUi>(
    engine: &E,
    ui: &U,
    request: SignInRequest<'_>,
    mut controls: Controls,
) -> AppResult<()> {
    let result = steps(engine, ui, &request, &mut controls).await;
    if let Err(err) = &result {
        let gave_up =
            [text::SIGN_IN_TIMED_OUT, text::SIGN_IN_SETUP_STALLED].contains(&err.message.as_str());
        if err.kind == ErrorKind::Cancelled || gave_up {
            // Frees rclone's callback port for the next attempt. Harmless if nothing waits.
            engine.stop_browser_wait().await;
        }
        engine.discard_stub(request.name).await;
    }
    result
}

async fn steps<E: SignInEngine, U: SignInUi>(
    engine: &E,
    ui: &U,
    request: &SignInRequest<'_>,
    controls: &mut Controls,
) -> AppResult<()> {
    let deadline = Instant::now() + request.timeout;
    let asks = asks_questions(request.rclone_type);
    let mut next: Option<(String, String)> = None;
    let mut announced = false;
    let mut browser_done = false;
    // Orbit opens the sign-in page itself (and shows the link). Without this rclone opens it too,
    // which gives two browser tabs on Windows (issue #7). rclone reads it during setup only and
    // does not save it in the config file (checked on 1.75.1 and 1.76.1).
    let mut parameters = request.params.clone();
    parameters.insert(NO_BROWSER_KEY.to_owned(), "true".to_owned());

    for _ in 0..MAX_STEPS {
        let mut opt = json!({ "obscure": true, "nonInteractive": true });
        if let Some((state, result)) = &next {
            opt["continue"] = json!(true);
            opt["state"] = json!(state);
            opt["result"] = json!(result);
        }
        let body = json!({
            "name": request.name,
            "type": request.rclone_type,
            "parameters": parameters,
            "opt": opt,
        });
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }

        // After the browser step every call should be quick; do not wait the full ten minutes.
        let limit = |from: Instant| deadline.min(from + request.setup_step_limit);
        let mut step_deadline = if browser_done {
            limit(Instant::now())
        } else {
            deadline
        };
        let answer = {
            let create = engine.create(&body, remaining);
            tokio::pin!(create);
            let mut ticker = tokio::time::interval(URL_POLL_INTERVAL);
            loop {
                tokio::select! {
                    result = &mut create => break result,
                    // Watch rclone's browser wait: the link appears when it starts, and goes away
                    // as soon as the browser comes back (before rclone fetches the token).
                    _ = ticker.tick(), if !browser_done => {
                        let url = engine.sign_in_url().await;
                        match (&url, announced) {
                            (Some(url), false) => {
                                ui.show_url(url);
                                ui.progress(SignInStep::WaitingForBrowser);
                                announced = true;
                            }
                            (None, true) => {
                                browser_done = true;
                                ui.progress(SignInStep::FinishingSetup);
                                step_deadline = limit(Instant::now());
                            }
                            _ => {}
                        }
                    }
                    _ = cancel_requested(&mut controls.cancel) => return Err(cancelled()),
                    _ = tokio::time::sleep_until(step_deadline) => {
                        return Err(if step_deadline < deadline { stalled() } else { timed_out() });
                    }
                }
            }
        };
        if announced && !browser_done && answer.is_ok() {
            browser_done = true;
            ui.progress(SignInStep::FinishingSetup);
        }
        let value = match answer {
            Ok(value) => value,
            // Cancel stops rclone's wait, which makes the create call fail. Report the cancel.
            Err(_) if *controls.cancel.borrow() => return Err(cancelled()),
            Err(err) if err.kind == ErrorKind::Rclone => {
                return Err(failed(err.details.unwrap_or(err.message)));
            }
            Err(err) => return Err(err),
        };

        let out: ConfigOut = serde_json::from_value(value)?;
        if out.state.is_empty() {
            ui.progress(SignInStep::Done);
            return Ok(());
        }
        let Some(option) = out.option else {
            return Err(failed(if out.error.is_empty() {
                format!("no question at state {}", out.state)
            } else {
                out.error
            }));
        };

        let result = match decide(asks, &option, &out.error)? {
            Step::Answer(answer) => {
                ui.progress(SignInStep::AnsweredAutomatically(option.name.clone()));
                answer
            }
            Step::Ask(question) => {
                ui.progress(SignInStep::Asked(option.name.clone()));
                ui.ask(&question);
                let answer = tokio::select! {
                    answer = controls.answers.recv() => match answer {
                        Some(answer) => answer.trim().to_owned(),
                        None => return Err(cancelled()),
                    },
                    _ = cancel_requested(&mut controls.cancel) => return Err(cancelled()),
                    _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
                };
                ui.progress(SignInStep::Answered(option.name.clone()));
                answer
            }
        };
        next = Some((out.state, result));
    }
    Err(failed("rclone kept asking questions".to_owned()))
}

/// Resolves once cancel is requested. Never resolves if the sender is gone without cancelling.
async fn cancel_requested(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Signs in with no follow-up questions answered by a person. Used by tests and for services
/// that never ask; a question that needs a person ends the sign-in as cancelled.
pub async fn create_with_browser(
    client: &RcClient,
    name: &str,
    rclone_type: &str,
    params: &BTreeMap<String, String>,
    on_url: impl Fn(&str) + Sync,
) -> AppResult<()> {
    struct UrlOnly<F>(F);
    impl<F: Fn(&str)> SignInUi for UrlOnly<F> {
        fn show_url(&self, url: &str) {
            (self.0)(url);
        }
        fn ask(&self, _question: &SignInQuestion) {}
    }
    let (_answers_tx, answers) = mpsc::channel(1);
    drop(_answers_tx);
    let (_cancel_tx, cancel) = watch::channel(false);
    run(
        client,
        &UrlOnly(on_url),
        SignInRequest {
            name,
            rclone_type,
            params,
            timeout: SIGN_IN_TIMEOUT,
            setup_step_limit: SETUP_STEP_LIMIT,
        },
        Controls { answers, cancel },
    )
    .await
}

/// Stops a sign-in that is waiting for the browser. The pending create call then fails.
pub async fn cancel(client: &RcClient) -> AppResult<()> {
    client
        .call_value("config/oauthstop", &json!({}))
        .await
        .map(|_| ())
}

// ---------------------------------------------------------------------------------------------
// One sign-in at a time

struct Session {
    answers: mpsc::Sender<String>,
    cancel: watch::Sender<bool>,
}

/// The sign-in in progress, if any. Only one runs at a time: rclone's callback server uses a
/// fixed port, and a second attempt would open a second browser tab. Also keeps a record of the
/// last attempt for "copy details" (steps and outcome only; no tokens, links or answers).
#[derive(Default)]
pub struct SignInSessions(Mutex<Option<Session>>, Mutex<Option<AttemptRecord>>);

/// What happened in the last sign-in attempt, for diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRecord {
    pub service: String,
    pub started: std::time::SystemTime,
    started_at: std::time::Instant,
    /// Seconds since the start, and the step.
    pub steps: Vec<(u64, String)>,
    pub outcome: Option<String>,
}

const MAX_RECORDED_STEPS: usize = 40;

/// Ends the session when the sign-in command returns, however it returns.
pub struct SessionGuard<'a>(&'a SignInSessions);

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl SignInSessions {
    pub fn begin(&self) -> AppResult<(SessionGuard<'_>, Controls)> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err(AppError::invalid(text::SIGN_IN_ALREADY_RUNNING));
        }
        let (answers_tx, answers) = mpsc::channel(1);
        let (cancel_tx, cancel) = watch::channel(false);
        *slot = Some(Session {
            answers: answers_tx,
            cancel: cancel_tx,
        });
        Ok((SessionGuard(self), Controls { answers, cancel }))
    }

    /// Starts a fresh record for diagnostics.
    pub fn record_start(&self, service: &str) {
        *self.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(AttemptRecord {
            service: service.to_owned(),
            started: std::time::SystemTime::now(),
            started_at: std::time::Instant::now(),
            steps: Vec::new(),
            outcome: None,
        });
    }

    pub fn record_step(&self, step: &str) {
        let mut slot = self.1.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = slot.as_mut().filter(|r| r.steps.len() < MAX_RECORDED_STEPS) {
            let secs = record.started_at.elapsed().as_secs();
            record.steps.push((secs, step.to_owned()));
        }
    }

    pub fn record_outcome(&self, outcome: &str) {
        if let Some(record) = self.1.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let secs = record.started_at.elapsed().as_secs();
            record.outcome = Some(format!("after {secs}s: {outcome}"));
        }
    }

    /// The last attempt, with how long ago its steps were when still running.
    pub fn last_attempt(&self) -> Option<AttemptRecord> {
        self.1.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn answer(&self, answer: String) -> AppResult<()> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let session = slot
            .as_ref()
            .ok_or_else(|| AppError::invalid(text::SIGN_IN_NOT_WAITING))?;
        session
            .answers
            .try_send(answer)
            .map_err(|_| AppError::invalid(text::SIGN_IN_NOT_WAITING))
    }

    /// Asks the running sign-in to stop. Returns false when none is running.
    pub fn cancel(&self) -> bool {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(session) => {
                let _ = session.cancel.send(true);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// A scripted engine: each create call takes the next scripted reply.
    #[derive(Default)]
    struct Script {
        replies: Mutex<VecDeque<AppResult<Value>>>,
        bodies: Mutex<Vec<Value>>,
        url: Option<String>,
        /// When set, the link is reported this many times, then rclone's wait ends.
        url_polls: Option<Mutex<u32>>,
        discarded: Mutex<Vec<String>>,
        stopped: Mutex<u32>,
        /// When set, a create call waits here until notified (stands in for the browser wait).
        hold: Option<Arc<tokio::sync::Notify>>,
    }

    impl Script {
        fn new(replies: Vec<AppResult<Value>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                ..Default::default()
            }
        }
        fn bodies(&self) -> Vec<Value> {
            self.bodies.lock().unwrap().clone()
        }
    }

    impl SignInEngine for Script {
        async fn create(&self, body: &Value, _timeout: Duration) -> AppResult<Value> {
            self.bodies.lock().unwrap().push(body.clone());
            if let Some(hold) = &self.hold {
                hold.notified().await;
            }
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(json!({ "State": "" })))
        }
        async fn sign_in_url(&self) -> Option<String> {
            if let Some(left) = &self.url_polls {
                let mut left = left.lock().unwrap();
                if *left == 0 {
                    return None;
                }
                *left -= 1;
            }
            self.url.clone()
        }
        async fn stop_browser_wait(&self) {
            *self.stopped.lock().unwrap() += 1;
        }
        async fn discard_stub(&self, name: &str) {
            self.discarded.lock().unwrap().push(name.to_owned());
        }
    }

    #[derive(Default)]
    struct Recorder {
        urls: Mutex<Vec<String>>,
        questions: Mutex<Vec<SignInQuestion>>,
        steps: Mutex<Vec<SignInStep>>,
    }

    impl SignInUi for Recorder {
        fn show_url(&self, url: &str) {
            self.urls.lock().unwrap().push(url.to_owned());
        }
        fn ask(&self, question: &SignInQuestion) {
            self.questions.lock().unwrap().push(question.clone());
        }
        fn progress(&self, step: SignInStep) {
            self.steps.lock().unwrap().push(step);
        }
    }

    fn question(state: &str, name: &str, default: &str, examples: &[(&str, &str)]) -> Value {
        json!({
            "State": state,
            "Error": "",
            "Option": {
                "Name": name,
                "DefaultStr": default,
                "Required": default.is_empty(),
                "Examples": examples.iter().map(|(v, h)| json!({ "Value": v, "Help": h })).collect::<Vec<_>>(),
            },
        })
    }

    fn is_local() -> Value {
        question(
            "*oauth-islocal,choose_type,,",
            "config_is_local",
            "true",
            &[("true", "Yes"), ("false", "No")],
        )
    }

    fn onedrive_types() -> Value {
        question(
            "choose_type_done",
            "config_type",
            "onedrive",
            &[
                ("onedrive", "OneDrive Personal or Business"),
                ("sharepoint", "Root Sharepoint site"),
                ("url", "Sharepoint site name or URL"),
                ("search", "Search for a Sharepoint site"),
                ("driveid", "Type in driveID (advanced)"),
                ("siteid", "Type in SiteID (advanced)"),
                ("path", "Sharepoint server-relative path (advanced)"),
            ],
        )
    }

    fn request<'a>(
        rclone_type: &'a str,
        params: &'a BTreeMap<String, String>,
    ) -> SignInRequest<'a> {
        SignInRequest {
            name: "Work",
            rclone_type,
            params,
            timeout: Duration::from_secs(5),
            setup_step_limit: Duration::from_secs(5),
        }
    }

    fn opt(body: &Value) -> &Value {
        &body["opt"]
    }

    #[tokio::test]
    async fn onedrive_question_answer_done() {
        let engine = Script::new(vec![
            Ok(is_local()),
            Ok(onedrive_types()),
            Ok(question(
                "driveid_final",
                "config_driveid",
                "b!abc",
                &[("b!abc", "OneDrive (personal)")],
            )),
            Ok(question(
                "driveid_final_end",
                "config_drive_ok",
                "true",
                &[("true", "Yes"), ("false", "No")],
            )),
            Ok(json!({ "State": "", "Option": null, "Error": "" })),
        ]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        // The wizard answers as soon as the question is shown.
        sessions.answer("onedrive".into()).unwrap();
        let params = BTreeMap::new();
        run(&engine, &ui, request("onedrive", &params), controls)
            .await
            .unwrap();

        let bodies = engine.bodies();
        assert_eq!(bodies.len(), 5);
        assert_eq!(
            opt(&bodies[0]),
            &json!({ "obscure": true, "nonInteractive": true })
        );
        assert_eq!(opt(&bodies[1])["state"], "*oauth-islocal,choose_type,,");
        assert_eq!(opt(&bodies[1])["result"], "true");
        assert_eq!(opt(&bodies[1])["continue"], true);
        assert_eq!(opt(&bodies[2])["state"], "choose_type_done");
        assert_eq!(opt(&bodies[2])["result"], "onedrive");
        // One drive: chosen without asking. Drive check: accepted.
        assert_eq!(opt(&bodies[3])["result"], "b!abc");
        assert_eq!(opt(&bodies[4])["result"], "true");
        for body in &bodies {
            assert_eq!(body["name"], "Work");
            assert_eq!(body["type"], "onedrive");
        }

        let questions = ui.questions.lock().unwrap();
        assert_eq!(
            questions.len(),
            1,
            "only the connection type needs a person"
        );
        let field = &questions[0].field;
        assert_eq!(field.key, "config_type");
        assert_eq!(field.default.as_deref(), Some("onedrive"));
        let QuestionKind::Choice { options } = &field.kind else {
            panic!("expected a choice");
        };
        let values: Vec<_> = options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, ["onedrive", "sharepoint", "url", "search"]);
        assert!(engine.discarded.lock().unwrap().is_empty());
        // The sign-in URL is only reported while a call waits for the browser; the scripted calls
        // here answer at once. `cancel_during_browser_wait_is_reported_as_cancel` covers the URL.
    }

    #[tokio::test]
    async fn several_drives_are_offered_as_a_choice() {
        let engine = Script::new(vec![
            Ok(question(
                "driveid_final",
                "config_driveid",
                "b!one",
                &[
                    ("b!one", "OneDrive (business)"),
                    ("b!two", "Documents (documentLibrary)"),
                ],
            )),
            Ok(json!({ "State": "" })),
        ]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        sessions.answer("b!two".into()).unwrap();
        let params = BTreeMap::new();
        run(&engine, &ui, request("onedrive", &params), controls)
            .await
            .unwrap();
        assert_eq!(opt(&engine.bodies()[1])["result"], "b!two");
        let questions = ui.questions.lock().unwrap();
        let QuestionKind::Choice { options } = &questions[0].field.kind else {
            panic!("expected a choice");
        };
        assert_eq!(options[1].label, "Documents (documentLibrary)");
    }

    #[tokio::test]
    async fn question_then_cancel_removes_the_stub() {
        let engine = Script::new(vec![Ok(is_local()), Ok(onedrive_types())]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::new();
        let flow = run(&engine, &ui, request("onedrive", &params), controls);
        let cancel = async {
            // Wait until the question is on screen, then press Cancel.
            while ui.questions.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            assert!(sessions.cancel());
        };
        let (result, ()) = tokio::join!(flow, cancel);
        let err = result.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Cancelled);
        assert_eq!(*engine.discarded.lock().unwrap(), ["Work"]);
        assert_eq!(*engine.stopped.lock().unwrap(), 1);
        assert_eq!(engine.bodies().len(), 2, "no call after the cancel");
        drop(guard);
        assert!(!sessions.cancel(), "session ends with the sign-in");
    }

    #[tokio::test]
    async fn cancel_during_browser_wait_is_reported_as_cancel() {
        let hold = Arc::new(tokio::sync::Notify::new());
        let engine = Script {
            hold: Some(hold.clone()),
            url: Some("http://127.0.0.1:53682/auth?state=x".into()),
            ..Script::new(vec![Err(AppError::new(ErrorKind::Rclone, "x")
                .with_details("oauth authentication was cancelled"))])
        };
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::new();
        let flow = run(&engine, &ui, request("dropbox", &params), controls);
        let cancel = async {
            while ui.urls.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            sessions.cancel();
            hold.notify_one();
        };
        let (result, ()) = tokio::join!(flow, cancel);
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        assert_eq!(*engine.discarded.lock().unwrap(), ["Work"]);
    }

    #[tokio::test]
    async fn google_drive_answers_everything_itself() {
        let engine = Script::new(vec![
            Ok(question(
                "client_id_warning",
                "config_shared_client_id",
                "false",
                &[("true", "Yes"), ("false", "No")],
            )),
            Ok(question(
                "*oauth-islocal,teamdrive,oauth,",
                "config_is_local",
                "true",
                &[("true", "Yes"), ("false", "No")],
            )),
            Ok(question(
                "teamdrive_config",
                "config_change_team_drive",
                "false",
                &[("true", "Yes"), ("false", "No")],
            )),
            Ok(json!({ "State": "" })),
        ]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::from([("scope".to_owned(), "drive".to_owned())]);
        run(&engine, &ui, request("drive", &params), controls)
            .await
            .unwrap();
        let bodies = engine.bodies();
        assert_eq!(opt(&bodies[1])["result"], "true", "keep the shared client");
        assert_eq!(opt(&bodies[2])["result"], "true", "use the browser");
        assert_eq!(opt(&bodies[3])["result"], "false", "rclone's default");
        assert_eq!(bodies[0]["parameters"]["scope"], "drive");
        for body in &bodies {
            assert_eq!(
                body["parameters"][NO_BROWSER_KEY], "true",
                "rclone must not open a second browser tab"
            );
        }
        assert!(ui.questions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dropbox_failure_removes_the_stub() {
        let engine = Script::new(vec![
            Ok(question(
                "*oauth-islocal,,,",
                "config_is_local",
                "true",
                &[],
            )),
            Err(AppError::new(ErrorKind::Rclone, "engine said no")
                .with_details("config failed to refresh token: bad code")),
        ]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::new();
        let err = run(&engine, &ui, request("dropbox", &params), controls)
            .await
            .unwrap_err();
        assert_eq!(err.message, text::SIGN_IN_FAILED);
        assert_eq!(
            err.details.as_deref(),
            Some("config failed to refresh token: bad code")
        );
        assert_eq!(*engine.discarded.lock().unwrap(), ["Work"]);
    }

    #[tokio::test]
    async fn a_rejected_answer_is_asked_again_with_a_note() {
        let mut retry = onedrive_types();
        retry["Error"] = json!("No drives found");
        let engine = Script::new(vec![Ok(retry), Ok(json!({ "State": "" }))]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        sessions.answer("sharepoint".into()).unwrap();
        let params = BTreeMap::new();
        run(&engine, &ui, request("onedrive", &params), controls)
            .await
            .unwrap();
        let questions = ui.questions.lock().unwrap();
        assert_eq!(
            questions[0].problem.as_deref(),
            Some(text::SIGN_IN_ANSWER_DID_NOT_WORK)
        );
        assert_eq!(
            questions[0].problem_details.as_deref(),
            Some("No drives found")
        );
    }

    #[tokio::test]
    async fn waiting_too_long_times_out_and_cleans_up() {
        let engine = Script::new(vec![Ok(onedrive_types())]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::new();
        let mut req = request("onedrive", &params);
        req.timeout = Duration::from_millis(50);
        let err = run(&engine, &ui, req, controls).await.unwrap_err();
        assert_eq!(err.message, text::SIGN_IN_TIMED_OUT);
        assert_eq!(*engine.discarded.lock().unwrap(), ["Work"]);
        assert_eq!(*engine.stopped.lock().unwrap(), 1);
    }

    #[test]
    fn only_one_sign_in_at_a_time() {
        let sessions = SignInSessions::default();
        let first = sessions.begin().unwrap();
        let err = sessions
            .begin()
            .err()
            .expect("second sign-in must be refused");
        assert_eq!(err.message, text::SIGN_IN_ALREADY_RUNNING);
        drop(first);
        assert!(
            sessions.begin().is_ok(),
            "free again once the first one ends"
        );
    }

    #[test]
    fn answering_with_nothing_waiting_is_refused() {
        let sessions = SignInSessions::default();
        assert!(sessions.answer("onedrive".into()).is_err());
        assert!(!sessions.cancel());
    }

    #[test]
    fn unknown_question_without_default_fails_plainly() {
        let option = RcOption {
            name: "config_mystery".into(),
            required: true,
            ..Default::default()
        };
        let err = decide(true, &option, "").unwrap_err();
        assert_eq!(err.message, text::SIGN_IN_FAILED);
        let err = decide(false, &option, "").unwrap_err();
        assert_eq!(err.message, text::SIGN_IN_FAILED);
    }

    #[test]
    fn question_serializes_like_a_form_field() {
        let step = decide(
            true,
            &RcOption {
                name: "config_site_url".into(),
                required: true,
                ..Default::default()
            },
            "",
        )
        .unwrap();
        let Step::Ask(question) = step else {
            panic!("expected a question");
        };
        let value = serde_json::to_value(&question).unwrap();
        assert_eq!(value["field"]["kind"], json!({ "kind": "text" }));
        assert_eq!(value["field"]["key"], "config_site_url");
        assert_eq!(value["field"]["default"], Value::Null);
        assert!(value.get("problem").is_none());
    }

    #[tokio::test]
    async fn setup_that_hangs_after_the_browser_is_reported_not_left_waiting() {
        // The browser comes back (the link goes away), then rclone never answers: the Windows
        // report in issue #7. Orbit must stop after the setup limit with a clear message.
        let hold = Arc::new(tokio::sync::Notify::new());
        let engine = Script {
            hold: Some(hold),
            url: Some("http://127.0.0.1:53682/auth?state=x".into()),
            url_polls: Some(Mutex::new(2)),
            ..Script::new(vec![])
        };
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        let params = BTreeMap::new();
        let mut req = request("onedrive", &params);
        req.timeout = Duration::from_secs(30);
        req.setup_step_limit = Duration::from_millis(300);
        let started = Instant::now();
        let err = run(&engine, &ui, req, controls).await.unwrap_err();
        assert_eq!(err.message, text::SIGN_IN_SETUP_STALLED);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "must not wait the full timeout"
        );
        let steps = ui.steps.lock().unwrap();
        assert_eq!(
            *steps,
            [SignInStep::WaitingForBrowser, SignInStep::FinishingSetup]
        );
        assert_eq!(*engine.discarded.lock().unwrap(), ["Work"]);
        assert_eq!(*engine.stopped.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn steps_are_reported_in_order() {
        let engine = Script::new(vec![
            Ok(is_local()),
            Ok(onedrive_types()),
            Ok(json!({ "State": "" })),
        ]);
        let ui = Recorder::default();
        let sessions = SignInSessions::default();
        let (_guard, controls) = sessions.begin().unwrap();
        sessions.answer("onedrive".into()).unwrap();
        let params = BTreeMap::new();
        run(&engine, &ui, request("onedrive", &params), controls)
            .await
            .unwrap();
        assert_eq!(
            *ui.steps.lock().unwrap(),
            [
                SignInStep::AnsweredAutomatically("config_is_local".into()),
                SignInStep::Asked("config_type".into()),
                SignInStep::Answered("config_type".into()),
                SignInStep::Done,
            ]
        );
    }

    #[test]
    fn rate_limit_errors_get_their_own_message() {
        let err = failed("oauth2: \"rate_limit_exceeded\" \"Rate Limit Exceeded\"".into());
        assert_eq!(err.message, text::SIGN_IN_RATE_LIMITED);
        assert!(err.details.unwrap().contains("rate_limit_exceeded"));
        assert_eq!(failed("bad code".into()).message, text::SIGN_IN_FAILED);
    }

    #[test]
    fn attempt_record_keeps_steps_and_outcome() {
        let sessions = SignInSessions::default();
        assert!(sessions.last_attempt().is_none());
        sessions.record_start("onedrive");
        sessions.record_step("waiting for the browser sign-in");
        sessions.record_outcome("failed: x");
        let record = sessions.last_attempt().unwrap();
        assert_eq!(record.service, "onedrive");
        assert_eq!(record.steps[0].1, "waiting for the browser sign-in");
        assert!(record.outcome.unwrap().ends_with("failed: x"));
    }
}
