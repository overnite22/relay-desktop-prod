//! Keyboard-interactive questions of SSH servers (MFA code after the key):
//! one modal dialog per question, queued when several connections ask at
//! once. The text comes from the server as is; the answer goes straight to
//! the connection and is never stored, logged nor kept in the dialog.

use super::*;
use std::collections::VecDeque;
use tokio::sync::oneshot;

struct Pending {
    question: ssh::Prompt,
    /// Entry name of the terminal tab, empty for bulk commands.
    label: String,
    reply: oneshot::Sender<Zeroizing<String>>,
}

thread_local! {
    /// Questions waiting for the user; the first one is on screen.
    static QUEUE: RefCell<VecDeque<Pending>> = const { RefCell::new(VecDeque::new()) };
}

/// Asks the questions of one connection (`label`: entry name, or empty).
/// Closing the window or the connection cancels the question.
pub fn prompter(ui: &AppWindow, label: &str) -> ssh::Prompter {
    let weak = ui.as_weak();
    let label = label.to_owned();
    Arc::new(move |question| {
        let (reply, answer) = oneshot::channel();
        let (weak, label) = (weak.clone(), label.clone());
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                QUEUE.with_borrow_mut(|q| q.push_back(Pending { question, label, reply }));
                show(&ui);
            }
        });
        Box::pin(async move { answer.await.ok() })
    })
}

/// Text of the server, without control characters and of a sane length.
fn clean(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control() || *c == '\n').take(600).collect();
    s.trim().to_owned()
}

/// Shows the first question still awaited (connections that gave up are
/// dropped), or closes the dialog.
fn show(ui: &AppWindow) {
    let head = QUEUE.with_borrow_mut(|q| {
        while q.front().is_some_and(|p| p.reply.is_closed()) {
            q.pop_front();
            ui.set_kbd_open(false);
        }
        q.front().map(|p| (p.question.clone(), p.label.clone()))
    });
    let Some((q, label)) = head else {
        ui.set_kbd_open(false);
        ui.set_kbd_answer("".into());
        return;
    };
    if ui.get_kbd_open() {
        return;
    }
    let host = clean(&q.host);
    ui.set_kbd_title(
        match clean(&label) {
            l if l.is_empty() => format!("Authentification SSH : {host}"),
            l => format!("Authentification SSH : {l}"),
        }
        .into(),
    );
    ui.set_kbd_host(format!("{}@{host}", clean(&q.username)).into());
    ui.set_kbd_name(clean(&q.name).into());
    ui.set_kbd_instructions(clean(&q.instructions).into());
    let prompt = clean(&q.prompt);
    ui.set_kbd_prompt(if prompt.is_empty() { "Réponse".into() } else { prompt.into() });
    ui.set_kbd_echo(q.echo);
    ui.set_kbd_step(if q.count > 1 {
        format!("Question {} sur {}", q.index, q.count).into()
    } else {
        "".into()
    });
    ui.set_kbd_answer("".into());
    ui.set_kbd_open(true);
}

/// OK (`answer`) or Annuler (`None`) on the question on screen.
fn reply(ui: &AppWindow, answer: Option<Zeroizing<String>>) {
    ui.set_kbd_answer("".into());
    ui.set_kbd_open(false);
    if let Some(p) = QUEUE.with_borrow_mut(|q| q.pop_front()) {
        if let Some(answer) = answer {
            let _ = p.reply.send(answer);
        }
    }
    show(ui);
}

/// Wires the dialog; the timer closes it when its connection is gone.
pub fn install(ui: &AppWindow) -> slint::Timer {
    let w = ui.as_weak();
    ui.on_kbd_ok(move || {
        if let Some(ui) = w.upgrade() {
            let answer = Zeroizing::new(ui.get_kbd_answer().to_string());
            reply(&ui, Some(answer));
        }
    });
    let w = ui.as_weak();
    ui.on_kbd_cancel(move || {
        if let Some(ui) = w.upgrade() {
            reply(&ui, None);
        }
    });
    let w = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(500), move || {
        if let Some(ui) = w.upgrade() {
            if ui.get_kbd_open() && QUEUE.with_borrow(|q| q.front().is_none_or(|p| p.reply.is_closed())) {
                show(&ui);
            }
        }
    });
    timer
}
