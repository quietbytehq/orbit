//! Integration tests for remote management against a real `rclone rcd`.
//!
//! The local backend stands in for cloud accounts. The sign-in tests drive rclone's browser flow
//! up to the callback, using a bogus code, since no real account is available here.

mod common;

use common::{spec, wait_for_version};
use orbit_lib::error::ErrorKind;
use orbit_lib::rclone::process::RcdProcess;
use orbit_lib::remotes::health::RemoteHealth;
use orbit_lib::remotes::oauth;
use orbit_lib::remotes::store;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// rclone's sign-in callback server always uses 127.0.0.1:53682, so sign-in tests take turns.
static CALLBACK_PORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Starts rcd for a test, or returns None (after a note) when rclone is not available.
async fn start(dir: &std::path::Path) -> Option<RcdProcess> {
    let Some(binary) = common::find_rclone() else {
        eprintln!("skipping: no rclone found (set ORBIT_TEST_RCLONE)");
        return None;
    };
    let process = RcdProcess::spawn(&spec(binary, dir)).unwrap();
    wait_for_version(&process).await;
    Some(process)
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[tokio::test]
async fn local_remote_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let Some(process) = start(dir.path()).await else {
        return;
    };
    let client = process.client();

    store::create(&client, "orbit-local", "local", &BTreeMap::new())
        .await
        .unwrap();
    assert!(store::exists(&client, "orbit-local").await.unwrap());

    let listed = store::list(&client).await.unwrap();
    let remote = listed
        .iter()
        .find(|r| r.name == "orbit-local")
        .expect("listed");
    assert_eq!(remote.rclone_type, "local");
    assert!(remote.provider_id.is_none());

    let test = store::test(&client, "orbit-local").await.unwrap();
    assert!(test.ok, "local remote should connect: {}", test.message);

    // Update keeps untouched keys and changes the one we pass.
    store::update(&client, "orbit-local", &params(&[("nounc", "true")]))
        .await
        .unwrap();
    let form = store::form(&client, "orbit-local").await.unwrap_err();
    assert_eq!(
        form.kind,
        ErrorKind::Unsupported,
        "local is not a wizard type, so no edit form"
    );

    store::rename(&client, "orbit-local", "orbit-renamed")
        .await
        .unwrap();
    assert!(!store::exists(&client, "orbit-local").await.unwrap());
    assert!(store::exists(&client, "orbit-renamed").await.unwrap());

    store::delete(&client, "orbit-renamed").await.unwrap();
    assert!(!store::exists(&client, "orbit-renamed").await.unwrap());

    process.stop().await;
}

#[tokio::test]
async fn sftp_form_hides_saved_password() {
    let dir = tempfile::tempdir().unwrap();
    let Some(process) = start(dir.path()).await else {
        return;
    };
    let client = process.client();

    // Port 1 on loopback is essentially never open, so the connection test fails quickly.
    let sftp = params(&[
        ("host", "127.0.0.1"),
        ("port", "1"),
        ("user", "ana"),
        ("pass", "hunter2-secret"),
    ]);
    store::create(&client, "orbit-sftp", "sftp", &sftp)
        .await
        .unwrap();

    let form = store::form(&client, "orbit-sftp").await.unwrap();
    assert_eq!(form.provider_id, "sftp");
    assert_eq!(form.saved_secrets, vec!["pass".to_owned()]);
    assert_eq!(form.values["host"], "127.0.0.1");
    assert!(!form.values.contains_key("pass"));
    let serialized = serde_json::to_string(&form).unwrap();
    assert!(
        !serialized.contains("hunter2"),
        "the stored password must not reach the UI"
    );

    let result = store::test(&client, "orbit-sftp").await.unwrap();
    assert!(!result.ok);
    assert!(
        result.message.contains("refused") || result.message.contains("reach"),
        "{}",
        result.message
    );

    process.stop().await;
}

#[tokio::test]
async fn browser_sign_in_reports_url_and_can_be_cancelled() {
    let _port = CALLBACK_PORT.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let Some(process) = start(dir.path()).await else {
        return;
    };
    let client = process.client();

    // rclone's callback server listens on a fixed port. Skip if something else holds it.
    if std::net::TcpListener::bind("127.0.0.1:53682").is_err() {
        eprintln!("skipping: 127.0.0.1:53682 is in use");
        process.stop().await;
        return;
    }

    // Bogus code: rclone reports the sign-in as failed instead of waiting forever.
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = urls.clone();
    let body = params(&[("scope", "drive")]);
    let started = Instant::now();
    let sign_in = tokio::spawn({
        let client = client.clone();
        async move {
            oauth::create_with_browser(&client, "orbit-drive", "drive", &body, move |url| {
                sink.lock().unwrap().push(url.to_owned());
            })
            .await
        }
    });

    let url = wait_for_url(&urls).await;
    assert!(
        url.starts_with("http://127.0.0.1:53682/auth?state="),
        "{url}"
    );
    let state = url.split("state=").nth(1).unwrap();
    // On Windows rclone can close this connection without a reply once it has the code; what
    // matters is that the sign-in below ends with an error, so a dropped reply is not a failure.
    match reqwest::get(format!("http://127.0.0.1:53682/?state={state}&code=bogus")).await {
        Ok(callback) => assert!(callback.status().is_success()),
        Err(err) => eprintln!("callback ended without a reply (tolerated): {err}"),
    }

    let outcome = tokio::time::timeout(Duration::from_secs(90), sign_in)
        .await
        .expect("sign-in should finish")
        .unwrap();
    assert!(outcome.is_err(), "a bogus code must not succeed");
    assert!(started.elapsed() < Duration::from_secs(90));
    assert!(
        !store::exists(&client, "orbit-drive").await.unwrap(),
        "failed sign-in must not leave a remote"
    );

    // Second run: cancel while waiting.
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = urls.clone();
    let sign_in = tokio::spawn({
        let client = client.clone();
        async move {
            oauth::create_with_browser(
                &client,
                "orbit-drive",
                "drive",
                &BTreeMap::new(),
                move |url| {
                    sink.lock().unwrap().push(url.to_owned());
                },
            )
            .await
        }
    });
    wait_for_url(&urls).await;
    oauth::cancel(&client).await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(30), sign_in)
        .await
        .expect("cancel should end sign-in")
        .unwrap();
    assert!(outcome.is_err());

    process.stop().await;
}

async fn wait_for_url(urls: &Arc<Mutex<Vec<String>>>) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(url) = urls.lock().unwrap().first().cloned() {
            return url;
        }
        assert!(Instant::now() < deadline, "no sign-in URL was reported");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn smb_share_is_stored_and_used_for_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let Some(process) = start(dir.path()).await else {
        return;
    };
    let client = process.client();
    let closed_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let smb = orbit_lib::remotes::providers::find("smb").unwrap();
    let params = orbit_lib::remotes::providers::build_parameters(
        smb,
        &params(&[
            ("host", "127.0.0.1"),
            ("share", "docs"),
            ("user", "ana"),
            ("pass", "hunter2"),
            ("port", &closed_port.to_string()),
        ]),
        None,
    )
    .unwrap();
    store::create(&client, "orbit-smb", "smb", &params)
        .await
        .unwrap();

    let summary = store::list(&client)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.name == "orbit-smb")
        .unwrap();
    assert_eq!(summary.provider_id.as_deref(), Some("smb"));
    assert_eq!(summary.start_path, "docs", "the share is the start path");

    let form = store::form(&client, "orbit-smb").await.unwrap();
    assert_eq!(form.values.get("share").map(String::as_str), Some("docs"));
    assert_eq!(
        form.values.get("host").map(String::as_str),
        Some("127.0.0.1")
    );
    assert!(
        !form.values.contains_key("pass"),
        "the password never comes back"
    );
    assert!(form.saved_secrets.contains(&"pass".to_owned()));

    // Nothing listens on that port, so the check fails with a plain message and raw details.
    let result = store::test(&client, "orbit-smb").await.unwrap();
    assert!(!result.ok);
    assert!(
        !result.message.is_empty() && !result.message.to_lowercase().contains("rclone"),
        "{}",
        result.message
    );
    assert!(result.details.as_deref().is_some_and(|d| !d.is_empty()));

    store::delete(&client, "orbit-smb").await.unwrap();
    process.stop().await;
}

#[test]
fn health_defaults_are_unknown() {
    let health = orbit_lib::remotes::health::HealthStore::default();
    assert_eq!(health.get("anything"), RemoteHealth::Unknown);
}

/// Collects what the wizard would see.
#[derive(Default)]
struct Seen {
    urls: Mutex<Vec<String>>,
    questions: Mutex<Vec<oauth::SignInQuestion>>,
}

impl oauth::SignInUi for Seen {
    fn show_url(&self, url: &str) {
        self.urls.lock().unwrap().push(url.to_owned());
    }
    fn ask(&self, question: &oauth::SignInQuestion) {
        self.questions.lock().unwrap().push(question.clone());
    }
}

/// OneDrive goes through rclone's non-interactive flow up to the browser step, and a cancel there
/// ends the sign-in as cancelled with no half-made entry left behind.
#[tokio::test]
async fn onedrive_sign_in_reaches_browser_and_cancel_cleans_up() {
    let _port = CALLBACK_PORT.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let Some(process) = start(dir.path()).await else {
        return;
    };
    let client = process.client();
    if std::net::TcpListener::bind("127.0.0.1:53682").is_err() {
        eprintln!("skipping: 127.0.0.1:53682 is in use");
        process.stop().await;
        return;
    }

    let sessions = Arc::new(oauth::SignInSessions::default());
    let seen = Arc::new(Seen::default());
    let sign_in = tokio::spawn({
        let client = client.clone();
        let sessions = sessions.clone();
        let seen = seen.clone();
        async move {
            let (_guard, controls) = sessions.begin().unwrap();
            let params = BTreeMap::new();
            oauth::run(
                &client,
                &*seen,
                oauth::SignInRequest {
                    name: "orbit-onedrive",
                    rclone_type: "onedrive",
                    params: &params,
                    timeout: Duration::from_secs(60),
                },
                controls,
            )
            .await
        }
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.urls.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no sign-in URL reported");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let url = seen.urls.lock().unwrap()[0].clone();
    assert!(
        url.starts_with("http://127.0.0.1:53682/auth?state="),
        "{url}"
    );
    assert!(
        seen.questions.lock().unwrap().is_empty(),
        "nothing to ask before the browser step"
    );
    // A second sign-in while this one runs is refused, so no second browser tab opens.
    assert!(sessions.begin().is_err());

    // What the Cancel button does: flag the session, then stop rclone's wait. The flow may already
    // have stopped the wait itself, so "nothing in progress" is fine here.
    assert!(sessions.cancel());
    let _ = oauth::cancel(&client).await;
    let outcome = tokio::time::timeout(Duration::from_secs(30), sign_in)
        .await
        .expect("cancel should end sign-in")
        .unwrap();
    assert_eq!(outcome.unwrap_err().kind, ErrorKind::Cancelled);
    assert!(
        !store::exists(&client, "orbit-onedrive").await.unwrap(),
        "cancelled sign-in must not leave an entry"
    );
    process.stop().await;
}
