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
    steps: Mutex<Vec<oauth::SignInStep>>,
}

impl oauth::SignInUi for Seen {
    fn show_url(&self, url: &str) {
        self.urls.lock().unwrap().push(url.to_owned());
    }
    fn ask(&self, question: &oauth::SignInQuestion) {
        self.questions.lock().unwrap().push(question.clone());
    }
    fn progress(&self, step: oauth::SignInStep) {
        self.steps.lock().unwrap().push(step);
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
                    setup_step_limit: oauth::SETUP_STEP_LIMIT,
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

/// A stand-in for Microsoft's token endpoint: answers every request with a made-up token.
async fn fake_token_server(hang: bool) -> (String, Arc<Mutex<u32>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(0u32));
    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            *counter.lock().unwrap() += 1;
            if hang {
                // Holds the connection open and never answers, like a blocked network.
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    drop(stream);
                });
                continue;
            }
            let mut buf = vec![0u8; 16 * 1024];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"access_token":"fake-access","token_type":"Bearer","refresh_token":"fake-refresh","expires_in":3600}"#;
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    (base, hits)
}

/// What a browser does after the person signs in: calls rclone's callback with a code.
/// Goes through "localhost", as the browser does, so name lookup on the test machine is covered.
fn browser_returns(state: &str) -> String {
    use std::io::{Read, Write};
    let mut stream =
        std::net::TcpStream::connect(("localhost", 53682)).expect("callback reachable");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let request = format!(
        "GET /?state={state}&code=fake-code HTTP/1.1\r\nHost: localhost:53682\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut page = String::new();
    let _ = stream.read_to_string(&mut page);
    page
}

/// The case from issue #7: the browser shows "Success", then Orbit must move on to OneDrive's
/// next question instead of staying on the waiting screen. A fake token endpoint stands in for
/// Microsoft, so this runs without an account (and on Windows in CI).
#[tokio::test]
async fn onedrive_moves_on_after_the_browser_says_success() {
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
    let (token_base, token_hits) = fake_token_server(false).await;

    let sessions = Arc::new(oauth::SignInSessions::default());
    let seen = Arc::new(Seen::default());
    let sign_in = tokio::spawn({
        let client = client.clone();
        let sessions = sessions.clone();
        let seen = seen.clone();
        let params = params(&[
            ("client_id", "orbit-test"),
            ("client_secret", "orbit-test"),
            ("auth_url", &format!("{token_base}/authorize")),
            ("token_url", &format!("{token_base}/token")),
        ]);
        async move {
            let (_guard, controls) = sessions.begin().unwrap();
            oauth::run(
                &client,
                &*seen,
                oauth::SignInRequest {
                    name: "orbit-onedrive-success",
                    rclone_type: "onedrive",
                    params: &params,
                    timeout: Duration::from_secs(120),
                    setup_step_limit: Duration::from_secs(60),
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
    let state = url
        .split("state=")
        .nth(1)
        .expect("state in link")
        .to_owned();

    let page = tokio::task::spawn_blocking(move || browser_returns(&state))
        .await
        .unwrap();
    assert!(page.starts_with("HTTP/1.1 200"), "callback page: {page}");

    let deadline = Instant::now() + Duration::from_secs(45);
    while seen.questions.lock().unwrap().is_empty() {
        assert!(
            !sign_in.is_finished(),
            "sign-in ended before the next question: {:?}",
            seen.steps.lock().unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "stuck after the browser said Success; steps: {:?}",
            seen.steps.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        *token_hits.lock().unwrap() >= 1,
        "rclone fetched the token from the stand-in"
    );
    assert_eq!(seen.questions.lock().unwrap()[0].field.key, "config_type");
    let steps = seen.steps.lock().unwrap().clone();
    assert!(
        steps.contains(&oauth::SignInStep::FinishingSetup),
        "the wizard is told the browser came back: {steps:?}"
    );

    assert!(sessions.cancel());
    let outcome = tokio::time::timeout(Duration::from_secs(30), sign_in)
        .await
        .expect("cancel should end sign-in")
        .unwrap();
    assert_eq!(outcome.unwrap_err().kind, ErrorKind::Cancelled);
    assert!(
        !store::exists(&client, "orbit-onedrive-success")
            .await
            .unwrap(),
        "cancelled sign-in must not leave an entry"
    );
    process.stop().await;
}

/// If the token fetch hangs after "Success" (a blocked network, say), Orbit stops after the setup
/// limit with a clear message instead of waiting the full ten minutes.
#[tokio::test]
async fn hanging_setup_after_success_is_reported() {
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
    let (token_base, _hits) = fake_token_server(true).await;
    let sessions = Arc::new(oauth::SignInSessions::default());
    let seen = Arc::new(Seen::default());
    let sign_in = tokio::spawn({
        let client = client.clone();
        let sessions = sessions.clone();
        let seen = seen.clone();
        let params = params(&[
            ("client_id", "orbit-test"),
            ("client_secret", "orbit-test"),
            ("auth_url", &format!("{token_base}/authorize")),
            ("token_url", &format!("{token_base}/token")),
        ]);
        async move {
            let (_guard, controls) = sessions.begin().unwrap();
            oauth::run(
                &client,
                &*seen,
                oauth::SignInRequest {
                    name: "orbit-onedrive-hang",
                    rclone_type: "onedrive",
                    params: &params,
                    timeout: Duration::from_secs(120),
                    setup_step_limit: Duration::from_secs(5),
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
    let state = url.split("state=").nth(1).unwrap().to_owned();
    let page = tokio::task::spawn_blocking(move || browser_returns(&state))
        .await
        .unwrap();
    assert!(page.starts_with("HTTP/1.1 200"), "callback page: {page}");

    let outcome = tokio::time::timeout(Duration::from_secs(40), sign_in)
        .await
        .expect("Orbit must give up on a hanging setup")
        .unwrap();
    let err = outcome.unwrap_err();
    assert_eq!(err.message, orbit_lib::text::SIGN_IN_SETUP_STALLED);
    assert!(
        seen.steps
            .lock()
            .unwrap()
            .contains(&oauth::SignInStep::FinishingSetup)
    );
    assert!(!store::exists(&client, "orbit-onedrive-hang").await.unwrap());
    process.stop().await;
}
