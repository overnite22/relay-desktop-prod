//! Interactive SSH sessions for embedded terminals (russh, pure Rust).
//!
//! Host keys are pinned per `host:port` in a JSON file: the first key seen is
//! recorded (trust on first use); a later change aborts the connection and is
//! reported with both fingerprints so the user can trust the new key.
//!
//! Authentication tries the agent, the key, the password, then
//! keyboard-interactive (RFC 4256): servers with MFA (`AuthenticationMethods
//! publickey,keyboard-interactive`) answer the key with a partial success and
//! then ask for a code, which only the user types ([`Prompter`]).

use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, MethodKind, MethodSet};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

#[derive(Default)]
pub struct Params {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<Zeroizing<String>>,
    pub private_key: Option<Zeroizing<String>>,
    pub passphrase: Option<Zeroizing<String>>,
    pub cols: u16,
    pub rows: u16,
    pub known_hosts: PathBuf,
    /// Seconds between keepalives (0 = none).
    pub keepalive: u32,
    /// Try the keys of the local SSH agent (OpenSSH agent pipe, then Pageant).
    pub agent: bool,
    /// Private key file read when `private_key` is empty.
    pub key_file: Option<PathBuf>,
    /// Environment sent before the shell (LANG, LC_ALL); servers often refuse it.
    pub env: Vec<(String, String)>,
    /// Asks the user the keyboard-interactive questions (MFA code); without
    /// it only a password question can be answered, with `password`.
    pub prompter: Option<Prompter>,
    /// Port forwarding run with the session (see [`crate::tunnel`]).
    pub tunnels: crate::tunnel::Board,
    /// Only the tunnels: no terminal is opened.
    pub tunnels_only: bool,
    /// Way to the server, when it may go through Relay.
    pub router: Option<crate::route::Router>,
}

/// One keyboard-interactive question, shown as the server sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// `host:port` of the connection and the user being authenticated.
    pub host: String,
    pub username: String,
    /// Name and instruction of the request (often empty).
    pub name: String,
    pub instructions: String,
    /// The question; `echo` false means a masked answer (code, password).
    pub prompt: String,
    pub echo: bool,
    /// 1-based position of the question in its request, and their number.
    pub index: usize,
    pub count: usize,
}

/// Answer to a [`Prompt`]; `None` cancels the authentication. The answer is
/// moved into the reply to the server: never stored, logged nor put in the vault.
pub type Answer = Pin<Box<dyn Future<Output = Option<Zeroizing<String>>> + Send>>;
pub type Prompter = Arc<dyn Fn(Prompt) -> Answer + Send + Sync>;

#[derive(Debug)]
pub enum Event {
    /// Authenticated shell; `new_key` is true when the host key was just pinned.
    Connected {
        fingerprint: String,
        new_key: bool,
        /// Carried by the Relay server.
        relayed: bool,
    },
    Data(Vec<u8>),
    /// The pinned host key differs (sent just before `Closed`).
    KeyChanged(KeyChange),
    Closed(Option<String>),
}

/// A host key that no longer matches the pinned one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    /// `host:port` entry of the known hosts file.
    pub host_id: String,
    /// SHA256 fingerprints of the pinned and of the presented keys.
    pub old: String,
    pub new: String,
    /// Presented key (OpenSSH line), pinned by [`trust_key`].
    pub key: String,
}

impl KeyChange {
    pub fn message(&self) -> String {
        format!("la clé d'hôte de {} a changé ({}) : connexion refusée", self.host_id, self.new)
    }
}

/// SHA256 fingerprint of an OpenSSH public key line.
pub fn fingerprint(line: &str) -> Option<String> {
    russh::keys::PublicKey::from_openssh(line.trim())
        .ok()
        .map(|k| k.fingerprint(HashAlg::Sha256).to_string())
}

/// Pins the new key of a [`KeyChange`] ("Faire confiance à la nouvelle clé").
pub fn trust_key(known_hosts: &Path, change: &KeyChange) -> std::io::Result<()> {
    let mut known = load_known(known_hosts);
    known.insert(change.host_id.clone(), change.key.clone());
    save_known(known_hosts, &known)
}

#[derive(Debug)]
pub enum Input {
    Data(Vec<u8>),
    Resize(u16, u16),
    /// Opens the SFTP subsystem on a new channel of this connection.
    OpenSftp(tokio::sync::oneshot::Sender<Result<crate::sftp::Remote, String>>),
    Close,
}

enum KeyCheck {
    Known(String),
    New(String),
    Changed(KeyChange),
    Refused(String),
}

struct Client {
    host_id: String,
    known_hosts: PathBuf,
    check: Arc<Mutex<Option<KeyCheck>>>,
    forwards: crate::tunnel::Forwards,
}

fn load_known(path: &Path) -> BTreeMap<String, String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_known(path: &Path, known: &BTreeMap<String, String>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(known).unwrap_or_default())
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            *self.check.lock().unwrap() = Some(KeyCheck::Refused("certificat d'hôte non pris en charge".into()));
            return Ok(false);
        };
        let fp = key.fingerprint(HashAlg::Sha256).to_string();
        let line = key.to_openssh().unwrap_or_default();
        let mut known = load_known(&self.known_hosts);
        let verdict = match known.get(&self.host_id) {
            Some(k) if *k == line => KeyCheck::Known(fp),
            Some(old) => KeyCheck::Changed(KeyChange {
                host_id: self.host_id.clone(),
                old: fingerprint(old).unwrap_or_else(|| "illisible".into()),
                new: fp,
                key: line,
            }),
            None => {
                known.insert(self.host_id.clone(), line);
                let _ = save_known(&self.known_hosts, &known);
                KeyCheck::New(fp)
            }
        };
        let ok = matches!(verdict, KeyCheck::Known(_) | KeyCheck::New(_));
        *self.check.lock().unwrap() = Some(verdict);
        Ok(ok)
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.forwards.incoming(channel, connected_address, connected_port, reply).await;
        Ok(())
    }
}

/// Starts a session on `rt`; `events` is called from the runtime threads.
pub fn spawn(rt: &tokio::runtime::Handle, p: Params, events: impl Fn(Event) + Send + Sync + 'static) -> mpsc::UnboundedSender<Input> {
    let (tx, rx) = mpsc::unbounded_channel();
    let events = Arc::new(events);
    rt.spawn(async move {
        let e = events.clone();
        let result = run(p, rx, move |ev| e(ev)).await;
        events(Event::Closed(result.err()));
    });
    tx
}

/// Authenticated connection.
struct Opened {
    session: client::Handle<Client>,
    fingerprint: String,
    new_key: bool,
    relayed: bool,
}

/// Connects, checks the pinned host key and authenticates; a changed host key
/// is also returned in `changed`.
async fn open(p: &Params, changed: &mut Option<KeyChange>, forwards: crate::tunnel::Forwards) -> Result<Opened, String> {
    let check = Arc::new(Mutex::new(None));
    let handler = Client {
        host_id: format!("{}:{}", p.host, p.port),
        known_hosts: p.known_hosts.clone(),
        check: check.clone(),
        forwards,
    };
    let mut relayed = false;
    let stream = match &p.router {
        Some(r) => {
            let (stream, way) = r.connect(&p.host, p.port).await?;
            relayed = way == crate::route::Way::Relay;
            Some(stream)
        }
        None => None,
    };
    // Unanswered keepalives must not end a session the server still holds
    // during a cut of the network.
    let missed = match relayed {
        true => crate::route::HOLD / u64::from(p.keepalive.max(1)) + 2,
        false => 3,
    };
    let config = Arc::new(client::Config {
        inactivity_timeout: None,
        keepalive_interval: (p.keepalive > 0).then(|| std::time::Duration::from_secs(p.keepalive.into())),
        keepalive_max: missed as usize,
        ..Default::default()
    });
    let connect = async {
        match stream {
            Some(s) => client::connect_stream(config, s, handler).await,
            None => client::connect(config, (p.host.as_str(), p.port), handler).await,
        }
    };
    let mut session = match tokio::time::timeout(std::time::Duration::from_secs(15), connect).await {
        Err(_) => return Err(format!("{}:{} ne répond pas", p.host, p.port)),
        Ok(Err(e)) => {
            return Err(match check.lock().unwrap().take() {
                Some(KeyCheck::Changed(k)) => {
                    let msg = k.message();
                    *changed = Some(k);
                    msg
                }
                Some(KeyCheck::Refused(why)) => format!("clé d'hôte refusée : {why}"),
                _ => format!("connexion impossible : {e}"),
            })
        }
        Ok(Ok(s)) => s,
    };
    let (fingerprint, new_key) = match check.lock().unwrap().take() {
        Some(KeyCheck::New(fp)) => (fp, true),
        Some(KeyCheck::Known(fp)) => (fp, false),
        _ => (String::new(), false),
    };

    if let Err(e) = authenticate(&mut session, p).await {
        let _ = session.disconnect(russh::Disconnect::ByApplication, "", "fr").await;
        return Err(e);
    }
    Ok(Opened {
        session,
        fingerprint,
        new_key,
        relayed,
    })
}

/// Methods the server still accepts, from its last refusal (`None`: not
/// known yet, every method is worth a try).
#[derive(Default)]
struct Methods(Option<MethodSet>);

impl Methods {
    fn allows(&self, m: MethodKind) -> bool {
        self.0.as_ref().is_none_or(|set| set.contains(&m))
    }

    /// Records a refusal; a partial success (key accepted, code still
    /// required) lists the methods that remain.
    fn refused(&mut self, r: &AuthResult) {
        if let AuthResult::Failure { remaining_methods, .. } = r {
            self.0 = Some(remaining_methods.clone());
        }
    }
}

/// Shared by every SSH connection (terminal and its SFTP channel, bulk
/// commands): agent, key, password, then keyboard-interactive, each once,
/// as long as the server still accepts the method.
async fn authenticate(session: &mut client::Handle<Client>, p: &Params) -> Result<(), String> {
    let from_file = match (&p.key_file, p.private_key.as_deref().is_some_and(|k| !k.trim().is_empty())) {
        (Some(path), false) => Some(Zeroizing::new(
            std::fs::read_to_string(path).map_err(|e| format!("fichier de clé {} illisible : {e}", path.display()))?,
        )),
        _ => None,
    };
    let mut key = match p.private_key.as_ref().or(from_file.as_ref()).filter(|k| !k.trim().is_empty()) {
        Some(pem) => Some(decode_private_key(pem, p.passphrase.as_deref().map(String::as_str))?),
        None => None,
    };
    let mut agent = p.agent;
    let mut password = p.password.as_deref().filter(|pw| !pw.is_empty());
    // The saved password may answer a "Password:" question unless the
    // server already refused it (one refusal is enough for fail2ban).
    let mut saved = password;
    let mut interactive = true;
    let mut methods = Methods::default();
    let mut refusal = None;
    loop {
        if agent && methods.allows(MethodKind::PublicKey) {
            agent = false;
            match agent_auth(session, &p.username).await {
                Some(r) if r.success() => return Ok(()),
                Some(r) => methods.refused(&r),
                None => {}
            }
        } else if let Some(key) = key.take_if(|_| methods.allows(MethodKind::PublicKey)) {
            let key = Arc::new(key);
            let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
            let r = session
                .authenticate_publickey(&p.username, PrivateKeyWithHashAlg::new(key, hash))
                .await
                .map_err(|e| e.to_string())?;
            if r.success() {
                return Ok(());
            }
            methods.refused(&r);
        } else if methods.0.is_none() {
            // Nothing tried yet: learn the methods (`none`, not counted as a
            // failure by OpenSSH) before sending a password.
            let r = session.authenticate_none(p.username.as_str()).await.map_err(|e| e.to_string())?;
            if r.success() {
                return Ok(());
            }
            methods.0 = Some(MethodSet::empty());
            methods.refused(&r);
        } else if let Some(pw) = password.take_if(|_| methods.allows(MethodKind::Password)) {
            let r = session
                .authenticate_password(&p.username, pw.as_str())
                .await
                .map_err(|e| e.to_string())?;
            if r.success() {
                return Ok(());
            }
            methods.refused(&r);
            if !matches!(r, AuthResult::Failure { partial_success: true, .. }) && methods.allows(MethodKind::Password) {
                // Checked and refused (not merely an unsupported method).
                saved = None;
            }
        } else if interactive && methods.allows(MethodKind::KeyboardInteractive) && (p.prompter.is_some() || saved.is_some()) {
            interactive = false;
            match keyboard_interactive(session, p, saved).await? {
                None => return Ok(()),
                Some((r, why)) => {
                    refusal = why;
                    methods.refused(&r);
                }
            }
        } else {
            return Err(refusal.unwrap_or_else(|| format!("authentification refusée pour « {} »", p.username)));
        }
    }
}

/// A question that the saved password answers ("Password:", "Mot de passe :"),
/// never a code, a PIN or a new password.
fn asks_password(prompt: &str) -> bool {
    let q = prompt.to_lowercase();
    (q.contains("password") || q.contains("mot de passe") || q.contains("passwort"))
        && ![
            "code", "otp", "token", "one-time", "pin", "new", "nouveau", "retype", "confirm", "verif", "vérif",
        ]
        .iter()
        .any(|w| q.contains(w))
}

/// Keyboard-interactive exchange: answers every information request (none,
/// one or several questions) until the server decides. `Ok(None)` is a
/// success; a refusal comes with its message when the answers were refused.
async fn keyboard_interactive(
    session: &mut client::Handle<Client>,
    p: &Params,
    mut saved: Option<&String>,
) -> Result<Option<(AuthResult, Option<String>)>, String> {
    let host = format!("{}:{}", p.host, p.port);
    let lost = |e: russh::Error| format!("connexion perdue pendant l'authentification : {e}");
    let mut reply = session
        .authenticate_keyboard_interactive_start(p.username.as_str(), None)
        .await
        .map_err(lost)?;
    let (mut typed_code, mut typed_password, mut used_saved) = (false, false, false);
    for _ in 0..32 {
        let (name, instructions, prompts) = match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(None),
            KeyboardInteractiveAuthResponse::Failure {
                remaining_methods,
                partial_success,
            } => {
                let why = (!partial_success).then(|| {
                    let what = match (typed_code, typed_password || used_saved) {
                        (true, _) => "code refusé",
                        (false, true) => "mot de passe refusé",
                        (false, false) => "authentification refusée",
                    };
                    format!("{what} pour « {} »", p.username)
                });
                let r = AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                };
                return Ok(Some((r, why)));
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        let mut answers = Vec::with_capacity(prompts.len());
        for (i, q) in prompts.iter().enumerate() {
            if let Some(pw) = saved.filter(|_| !q.echo && asks_password(&q.prompt)) {
                // Once only: asked again, the password was wrong.
                saved = None;
                used_saved = true;
                answers.push(pw.as_str().to_owned());
                continue;
            }
            let Some(ask) = &p.prompter else {
                return Err(format!(
                    "le serveur demande « {} » : saisie interactive impossible ici",
                    q.prompt.trim()
                ));
            };
            let question = Prompt {
                host: host.clone(),
                username: p.username.clone(),
                name: name.clone(),
                instructions: instructions.clone(),
                prompt: q.prompt.clone(),
                echo: q.echo,
                index: i + 1,
                count: prompts.len(),
            };
            let Some(mut answer) = ask(question).await else {
                return Err("authentification annulée".into());
            };
            if asks_password(&q.prompt) {
                typed_password = true;
            } else {
                typed_code = true;
            }
            // Moved, not copied: the zeroized buffer is left empty.
            answers.push(std::mem::take(&mut *answer));
        }
        reply = session.authenticate_keyboard_interactive_respond(answers).await.map_err(lost)?;
    }
    Err("le serveur pose trop de questions : authentification abandonnée".into())
}

/// Uses the same decoder for the vault editor and for SSH authentication.
pub fn decode_private_key(key: &str, passphrase: Option<&str>) -> Result<russh::keys::PrivateKey, String> {
    russh::keys::decode_secret_key(key, passphrase.filter(|s| !s.is_empty())).map_err(|e| format!("clé privée illisible : {e}"))
}

/// Tries the keys of the local SSH agent: the answer to the last attempt, a
/// success or a partial success (code still required) ending the search;
/// errors only mean "not authenticated".
async fn agent_auth(session: &mut client::Handle<Client>, user: &str) -> Option<AuthResult> {
    #[cfg(windows)]
    {
        use russh::keys::agent::client::AgentClient;
        let mut last = None;
        if let Ok(mut agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            last = agent_try(session, user, &mut agent).await;
            if last.as_ref().is_some_and(accepted) {
                return last;
            }
        }
        if let Ok(mut agent) = AgentClient::connect_pageant().await {
            return agent_try(session, user, &mut agent).await.or(last);
        }
        last
    }
    #[cfg(not(windows))]
    {
        match russh::keys::agent::client::AgentClient::connect_env().await {
            Ok(mut agent) => agent_try(session, user, &mut agent).await,
            Err(_) => None,
        }
    }
}

/// Success, or partial success: the key was accepted.
fn accepted(r: &AuthResult) -> bool {
    matches!(r, AuthResult::Success | AuthResult::Failure { partial_success: true, .. })
}

async fn agent_try<S>(
    session: &mut client::Handle<Client>,
    user: &str,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
) -> Option<AuthResult>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use russh::keys::agent::AgentIdentity;
    let ids = agent.request_identities().await.ok()?;
    let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
    let mut last = None;
    for id in ids {
        let AgentIdentity::PublicKey { key, .. } = id else { continue };
        if let Ok(r) = session.authenticate_publickey_with(user, key, hash, agent).await {
            if accepted(&r) {
                return Some(r);
            }
            last = Some(r);
        }
    }
    last
}

async fn run(p: Params, mut rx: mpsc::UnboundedReceiver<Input>, events: impl Fn(Event)) -> Result<(), String> {
    let mut changed = None;
    // Closing the tab while a code is asked abandons the connection (the
    // pending question is dropped); other early inputs are replayed.
    let mut early = Vec::new();
    let forwards = crate::tunnel::Forwards::default();
    let opened = {
        let open = open(&p, &mut changed, forwards.clone());
        tokio::pin!(open);
        loop {
            tokio::select! {
                r = &mut open => break Some(r),
                input = rx.recv() => match input {
                    Some(Input::Close) | None => break None,
                    Some(other) => early.push(other),
                },
            }
        }
    };
    if let Some(k) = changed {
        events(Event::KeyChanged(k));
    }
    let Some(opened) = opened else { return Ok(()) };
    let Opened {
        session,
        fingerprint,
        new_key,
        relayed,
    } = opened?;
    let session = Arc::new(session);
    let connected = Event::Connected {
        fingerprint,
        new_key,
        relayed,
    };
    if p.tunnels_only {
        events(connected);
        let tunnels = crate::tunnel::run(session.clone(), forwards, p.tunnels.clone());
        let result = loop {
            tokio::select! {
                input = rx.recv() => if matches!(input, Some(Input::Close) | None) {
                    break Ok(());
                },
                // No channel tells that the connection is gone.
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => if session.is_closed() {
                    break Err("connexion SSH perdue".into());
                },
            }
        };
        tunnels.close().await;
        let _ = session.disconnect(russh::Disconnect::ByApplication, "", "fr").await;
        return result;
    }
    let mut channel = session.channel_open_session().await.map_err(|e| e.to_string())?;
    channel
        .request_pty(false, "xterm-256color", p.cols.into(), p.rows.into(), 0, 0, &[])
        .await
        .map_err(|e| e.to_string())?;
    for (name, value) in &p.env {
        let _ = channel.set_env(false, name.as_str(), value.as_str()).await;
    }
    channel.request_shell(false).await.map_err(|e| e.to_string())?;
    events(connected);
    let tunnels = crate::tunnel::run(session.clone(), forwards, p.tunnels.clone());

    let mut early = early.into_iter();
    loop {
        let input = match early.next() {
            Some(input) => Some(input),
            None => tokio::select! {
                msg = channel.wait() => {
                    match msg {
                        Some(ChannelMsg::Data { data }) => events(Event::Data(data.to_vec())),
                        Some(ChannelMsg::ExtendedData { data, .. }) => events(Event::Data(data.to_vec())),
                        Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                        _ => {}
                    }
                    continue;
                }
                input = rx.recv() => input,
            },
        };
        match input {
            Some(Input::Data(bytes)) => channel.data(&bytes[..]).await.map_err(|e| e.to_string())?,
            Some(Input::Resize(c, r)) => {
                let _ = channel.window_change(c.into(), r.into(), 0, 0).await;
            }
            Some(Input::OpenSftp(reply)) => {
                let _ = reply.send(open_sftp(&session, relayed).await);
            }
            Some(Input::Close) | None => {
                let _ = channel.close().await;
                break;
            }
        }
    }
    tunnels.close().await;
    let _ = session.disconnect(russh::Disconnect::ByApplication, "", "fr").await;
    Ok(())
}

/// `sftp` subsystem on a new channel of an authenticated connection.
async fn open_sftp(session: &client::Handle<Client>, relayed: bool) -> Result<crate::sftp::Remote, String> {
    let wait = std::time::Duration::from_secs(15);
    let mut channel = session
        .channel_open_session()
        .await
        .map_err(|e| format!("canal SFTP refusé : {e}"))?;
    channel.request_subsystem(true, "sftp").await.map_err(|e| e.to_string())?;
    loop {
        match tokio::time::timeout(wait, channel.wait()).await {
            Err(_) => return Err("le serveur ne répond pas à la demande SFTP".into()),
            Ok(Some(ChannelMsg::Success)) => break,
            Ok(Some(ChannelMsg::Failure)) | Ok(Some(ChannelMsg::Close)) | Ok(None) => {
                return Err("SFTP indisponible sur ce serveur (sous-système « sftp » refusé)".into())
            }
            Ok(Some(_)) => {}
        }
    }
    let patience = if relayed { crate::route::HOLD + 30 } else { 30 };
    crate::sftp::Remote::start(channel.into_stream(), patience).await
}

/// Outcome of a non-interactive command on one server.
#[derive(Debug, Default, Clone)]
pub struct ExecOutput {
    pub exit_code: Option<u32>,
    pub output: String,
    pub truncated: bool,
    pub fingerprint: String,
    pub new_key: bool,
}

/// Runs `command` without a terminal; stdout and stderr are merged and kept
/// up to `max_output` bytes. `stdin` is written first (sudo password).
pub async fn exec(p: &Params, command: &str, stdin: Option<Zeroizing<String>>, max_output: usize) -> Result<ExecOutput, String> {
    let Opened {
        session,
        fingerprint,
        new_key,
        ..
    } = open(p, &mut None, Default::default()).await?;
    let mut channel = session.channel_open_session().await.map_err(|e| e.to_string())?;
    channel.exec(true, command).await.map_err(|e| e.to_string())?;
    if let Some(input) = stdin {
        let _ = channel.data(input.as_bytes()).await;
        let _ = channel.eof().await;
    }
    let mut out = ExecOutput {
        fingerprint,
        new_key,
        ..Default::default()
    };
    let mut buf: Vec<u8> = Vec::new();
    let mut push = |data: &[u8], out: &mut ExecOutput| {
        let room = max_output.saturating_sub(buf.len());
        if data.len() > room {
            out.truncated = true;
        }
        buf.extend_from_slice(&data[..data.len().min(room)]);
    };
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => push(&data, &mut out),
            ChannelMsg::ExtendedData { data, .. } => push(&data, &mut out),
            ChannelMsg::ExitStatus { exit_status } => out.exit_code = Some(exit_status),
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    let _ = session.disconnect(russh::Disconnect::ByApplication, "", "fr").await;
    out.output = String::from_utf8_lossy(&buf).into_owned();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILQVkpVq0hrQctVoP4nMSPXxTz0apeHg3cgscn6o92Q+";

    #[test]
    fn password_questions() {
        for q in ["Password: ", "(test@example.test) Password:", "Mot de passe : ", "Passwort:"] {
            assert!(asks_password(q), "{q}");
        }
        for q in [
            "Code privacyIDEA (TOTP) : ",
            "One-time password: ",
            "Password + OTP: ",
            "New password: ",
            "Retype new password: ",
            "PIN: ",
            "Verification code: ",
        ] {
            assert!(!asks_password(q), "{q}");
        }
    }

    #[test]
    fn trust_new_key() {
        assert_eq!(
            fingerprint(KEY).as_deref(),
            Some("SHA256:b9mGdcaAQUTqkdZl25dEunmFN1ZVneY/mLOpNn925AM")
        );
        assert_eq!(fingerprint("pas une clé"), None);
        let dir = std::env::temp_dir().join(format!("relay-kh-{}", std::process::id()));
        let path = dir.join("known_hosts.json");
        save_known(
            &path,
            &BTreeMap::from([
                ("h:22".to_string(), "ancienne".to_string()),
                ("x:22".to_string(), "autre".to_string()),
            ]),
        )
        .unwrap();
        let change = KeyChange {
            host_id: "h:22".into(),
            old: "illisible".into(),
            new: "SHA256:b9mG".into(),
            key: KEY.into(),
        };
        assert!(change.message().contains("h:22"));
        trust_key(&path, &change).unwrap();
        let known = load_known(&path);
        assert_eq!(known.get("h:22").map(String::as_str), Some(KEY));
        assert_eq!(known.get("x:22").map(String::as_str), Some("autre"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
