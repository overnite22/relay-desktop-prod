//! Keyboard-interactive authentication (MFA) against an in-process russh
//! server on 127.0.0.1: the key gets a partial success, then the server asks
//! for a code without echo, like sshd + PAM privacyIDEA.
use relay_desktop_core::ssh::{self, Event, Input, Params, Prompt, Prompter};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Response, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zeroize::Zeroizing;

const CODE: &str = "Code privacyIDEA (TOTP) : ";

/// Questions asked after the first factor: one list per information request.
type Rounds = Vec<Vec<(&'static str, bool)>>;

#[derive(Clone)]
struct Rules {
    /// Methods announced by the server.
    methods: Vec<MethodKind>,
    /// Accepted key and password (first factor, or the only one).
    key: Option<PublicKey>,
    password: Option<&'static str>,
    /// Keyboard-interactive questions and the expected answers (flattened);
    /// with `key`, the key only gets a partial success.
    rounds: Option<Rounds>,
    answers: Vec<&'static str>,
}

struct Server {
    rules: Rules,
    key_ok: bool,
    round: usize,
    given: Vec<String>,
}

fn partial(prompts: &[(&'static str, bool)]) -> Auth {
    Auth::Partial {
        name: Cow::Borrowed("privacyIDEA"),
        instructions: Cow::Borrowed("Authentification à deux facteurs"),
        prompts: Cow::Owned(prompts.iter().map(|(q, echo)| (Cow::Borrowed(*q), *echo)).collect()),
    }
}

impl russh::server::Handler for Server {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _: &str, key: russh::server::VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        if self.rules.key.as_ref() != Some(key.public_key) {
            return Ok(Auth::reject());
        }
        if self.rules.rounds.is_none() {
            return Ok(Auth::Accept);
        }
        self.key_ok = true;
        Ok(Auth::Reject {
            proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])),
            partial_success: true,
        })
    }

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if self.rules.password == Some(password) {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_keyboard_interactive<'a>(&'a mut self, _: &str, _: &str, response: Option<Response<'a>>) -> Result<Auth, Self::Error> {
        let Some(rounds) = self.rules.rounds.clone() else {
            return Ok(Auth::reject());
        };
        if self.rules.key.is_some() && !self.key_ok {
            return Ok(Auth::reject());
        }
        match response {
            None => {
                (self.round, self.given) = (0, Vec::new());
                Ok(partial(&rounds[0]))
            }
            Some(answers) => {
                self.given.extend(answers.map(|b| String::from_utf8_lossy(&b).into_owned()));
                self.round += 1;
                if let Some(next) = rounds.get(self.round) {
                    return Ok(partial(next));
                }
                Ok(if self.given == self.rules.answers {
                    Auth::Accept
                } else {
                    Auth::reject()
                })
            }
        }
    }

    async fn channel_open_session(&mut self, _: Channel<Msg>, reply: ChannelOpenHandle, _: &mut Session) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(&mut self, id: ChannelId, _: &[u8], session: &mut Session) -> Result<(), Self::Error> {
        session.channel_success(id)?;
        session.data(id, b"ok\n".to_vec())?;
        session.exit_status_request(id, 0)?;
        session.eof(id)?;
        session.close(id)
    }
}

async fn serve(rules: Rules) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::new(russh::server::Config {
        keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))],
        methods: MethodSet::from(&rules.methods[..]),
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::ZERO),
        ..Default::default()
    });
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let handler = Server {
                rules: rules.clone(),
                key_ok: false,
                round: 0,
                given: Vec::new(),
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = russh::server::run_stream(config, socket, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    port
}

/// Key of the test user (synthetic seed).
fn user_key() -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]))
}

fn mfa_rules() -> Rules {
    Rules {
        methods: vec![MethodKind::PublicKey, MethodKind::KeyboardInteractive],
        key: Some(user_key().public_key().clone()),
        password: None,
        rounds: Some(vec![vec![(CODE, false)]]),
        answers: vec!["123456"],
    }
}

/// Answers the questions in order (`None` = Annuler) and records them.
fn scripted(answers: &[Option<&str>]) -> (Prompter, Arc<Mutex<Vec<Prompt>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(answers.iter().map(|a| a.map(str::to_owned)).collect::<Vec<_>>()));
    let s = seen.clone();
    let ask: Prompter = Arc::new(move |q: Prompt| {
        s.lock().unwrap().push(q);
        let next = {
            let mut queue = queue.lock().unwrap();
            if queue.is_empty() {
                None
            } else {
                queue.remove(0)
            }
        };
        Box::pin(async move { next.map(Zeroizing::new) })
    });
    (ask, seen)
}

fn params(port: u16, dir: &tempfile::TempDir) -> Params {
    Params {
        host: "127.0.0.1".into(),
        port,
        username: "test".into(),
        cols: 80,
        rows: 24,
        known_hosts: dir.path().join("known_hosts.json"),
        ..Default::default()
    }
}

fn with_key(mut p: Params) -> Params {
    p.private_key = Some(user_key().to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap());
    p
}

fn exec(rt: &tokio::runtime::Runtime, p: &Params) -> Result<ssh::ExecOutput, String> {
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), ssh::exec(p, "true", None, 64)).await })
        .expect("délai dépassé")
}

#[test]
fn key_then_good_code() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    let (ask, seen) = scripted(&[Some("123456")]);
    let mut p = with_key(params(port, &dir));
    // A saved password never answers the code question.
    p.password = Some(Zeroizing::new("mot de passe enregistré".into()));
    p.prompter = Some(ask);
    let out = exec(&rt, &p).unwrap();
    assert_eq!((out.exit_code, out.output.as_str()), (Some(0), "ok\n"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let q = &seen[0];
    assert_eq!(q.host, format!("127.0.0.1:{port}"));
    assert_eq!((q.username.as_str(), q.prompt.as_str(), q.echo), ("test", CODE, false));
    assert_eq!(
        (q.name.as_str(), q.instructions.as_str()),
        ("privacyIDEA", "Authentification à deux facteurs")
    );
    assert_eq!((q.index, q.count), (1, 1));
}

#[test]
fn wrong_code_is_refused() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    let (ask, seen) = scripted(&[Some("000000"), Some("123456")]);
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask);
    let err = exec(&rt, &p).unwrap_err();
    assert_eq!(err, "code refusé pour « test »");
    // No second try with the same connection.
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn cancel_aborts_cleanly() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    let (ask, seen) = scripted(&[None]);
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask.clone());
    assert_eq!(exec(&rt, &p).unwrap_err(), "authentification annulée");
    assert_eq!(seen.lock().unwrap().len(), 1);

    // Terminal tab: "Annuler" closes the session with the same message.
    let (tx, rx) = std::sync::mpsc::channel();
    let _input = ssh::spawn(rt.handle(), p, move |e| {
        let _ = tx.send(e);
    });
    match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
        Event::Closed(Some(e)) => assert_eq!(e, "authentification annulée"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn closing_the_tab_drops_the_question() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    // The question stays open until the tab is closed.
    let (asked_tx, asked) = std::sync::mpsc::channel::<tokio::sync::oneshot::Sender<Zeroizing<String>>>();
    let asked_tx = Mutex::new(asked_tx);
    let ask: Prompter = Arc::new(move |_| {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let _ = asked_tx.lock().unwrap().send(reply);
        Box::pin(async move { answer.await.ok() })
    });
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask);
    let (tx, rx) = std::sync::mpsc::channel();
    let input = ssh::spawn(rt.handle(), p, move |e| {
        let _ = tx.send(e);
    });
    let reply = asked.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(!reply.is_closed());
    input.send(Input::Close).unwrap();
    match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
        Event::Closed(None) => {}
        other => panic!("{other:?}"),
    }
    // The dialog sees that nobody waits for its answer any more.
    assert!(reply.is_closed());
}

#[test]
fn terminal_with_code_connects() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    let (ask, seen) = scripted(&[Some("123456")]);
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask);
    let (tx, rx) = std::sync::mpsc::channel();
    let input = ssh::spawn(rt.handle(), p, move |e| {
        let _ = tx.send(e);
    });
    // Sent while the code is asked: kept for the shell.
    input.send(Input::Resize(100, 30)).unwrap();
    match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
        Event::Connected { new_key, .. } => assert!(new_key),
        other => panic!("{other:?}"),
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    input.send(Input::Close).unwrap();
}

#[test]
fn several_questions_and_empty_request() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let rules = Rules {
        rounds: Some(vec![
            vec![("Compte de secours : ", true), (CODE, false)],
            vec![],
            vec![("Second code : ", false)],
        ]),
        answers: vec!["secours", "123456", "654321"],
        ..mfa_rules()
    };
    let port = rt.block_on(serve(rules));
    let (ask, seen) = scripted(&[Some("secours"), Some("123456"), Some("654321")]);
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask);
    assert_eq!(exec(&rt, &p).unwrap().exit_code, Some(0));
    let seen = seen.lock().unwrap();
    let asked: Vec<_> = seen.iter().map(|q| (q.prompt.as_str(), q.echo, q.index, q.count)).collect();
    assert_eq!(
        asked,
        [
            ("Compte de secours : ", true, 1, 2),
            (CODE, false, 2, 2),
            ("Second code : ", false, 1, 1)
        ]
    );
}

#[test]
fn saved_password_answers_password_question_only() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // Server offering only keyboard-interactive (PAM: password, then code).
    let rules = Rules {
        methods: vec![MethodKind::KeyboardInteractive],
        key: None,
        password: None,
        rounds: Some(vec![vec![("Password: ", false)], vec![(CODE, false)]]),
        answers: vec!["secret", "123456"],
    };
    let port = rt.block_on(serve(rules));
    let (ask, seen) = scripted(&[Some("123456")]);
    let mut p = params(port, &dir);
    p.password = Some(Zeroizing::new("secret".into()));
    p.prompter = Some(ask);
    assert_eq!(exec(&rt, &p).unwrap().exit_code, Some(0));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.iter().map(|q| q.prompt.as_str()).collect::<Vec<_>>(), [CODE]);
}

#[test]
fn code_cannot_be_typed_without_dialog() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let port = rt.block_on(serve(mfa_rules()));
    let mut p = with_key(params(port, &dir));
    p.password = Some(Zeroizing::new("secret".into()));
    let err = exec(&rt, &p).unwrap_err();
    assert!(err.contains("saisie interactive impossible"), "{err}");
}

#[test]
fn servers_without_keyboard_interactive() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let rules = Rules {
        methods: vec![MethodKind::PublicKey, MethodKind::Password],
        key: Some(user_key().public_key().clone()),
        password: Some("secret"),
        rounds: None,
        answers: vec![],
    };
    let port = rt.block_on(serve(rules));
    let (ask, seen) = scripted(&[Some("ne doit pas servir")]);

    // Key only.
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask.clone());
    assert_eq!(exec(&rt, &p).unwrap().exit_code, Some(0));

    // Password only.
    let mut p = params(port, &dir);
    p.password = Some(Zeroizing::new("secret".into()));
    p.prompter = Some(ask.clone());
    assert_eq!(exec(&rt, &p).unwrap().exit_code, Some(0));

    // Wrong password: plain refusal, no dialog.
    p.password = Some(Zeroizing::new("faux".into()));
    assert_eq!(exec(&rt, &p).unwrap_err(), "authentification refusée pour « test »");

    // Terminal tab with the key.
    let mut p = with_key(params(port, &dir));
    p.prompter = Some(ask);
    let (tx, rx) = std::sync::mpsc::channel();
    let input = ssh::spawn(rt.handle(), p, move |e| {
        let _ = tx.send(e);
    });
    match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
        Event::Connected { .. } => {}
        other => panic!("{other:?}"),
    }
    input.send(Input::Close).unwrap();
    assert!(seen.lock().unwrap().is_empty());
}

/// Live MFA server (sshd + PAM privacyIDEA), run from a host subject to MFA:
/// RELAY_TEST_KBD=host:port RELAY_TEST_KBD_USER=… RELAY_TEST_KBD_KEY=<key file>
/// RELAY_TEST_KBD_CODE=<code, or « annuler »> RELAY_TEST_KBD_EXPECT=ok|<error>
/// cargo test -p relay-desktop-core --test kbdint -- --ignored live_mfa --nocapture
/// The questions are printed, never the answer.
#[test]
#[ignore]
fn live_mfa() {
    let target = std::env::var("RELAY_TEST_KBD").unwrap();
    let (host, port) = target.rsplit_once(':').unwrap();
    let code = std::env::var("RELAY_TEST_KBD_CODE").unwrap();
    let expect = std::env::var("RELAY_TEST_KBD_EXPECT").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let answer = (code != "annuler").then_some(code);
    let ask: Prompter = Arc::new(move |q: Prompt| {
        println!(
            "question {}/{} de {}@{} : nom={:?} instruction={:?} invite={:?} écho={}",
            q.index, q.count, q.username, q.host, q.name, q.instructions, q.prompt, q.echo
        );
        let answer = answer.clone().map(Zeroizing::new);
        Box::pin(async move { answer })
    });
    let p = Params {
        host: host.into(),
        port: port.parse().unwrap(),
        username: std::env::var("RELAY_TEST_KBD_USER").unwrap(),
        key_file: Some(std::env::var("RELAY_TEST_KBD_KEY").unwrap().into()),
        known_hosts: dir.path().join("known_hosts.json"),
        prompter: Some(ask),
        cols: 80,
        rows: 24,
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let started = std::time::Instant::now();
    let r = rt.block_on(ssh::exec(&p, "id -un", None, 256));
    println!("résultat en {} ms : {r:?}", started.elapsed().as_millis());
    match (expect.as_str(), r) {
        ("ok", Ok(out)) => assert_eq!(out.exit_code, Some(0)),
        (want, Err(e)) => assert_eq!(e, want),
        (want, other) => panic!("attendu {want:?}, obtenu {other:?}"),
    }
}
