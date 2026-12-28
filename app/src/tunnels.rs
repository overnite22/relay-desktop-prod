//! SSH tunnels: table of the side panel, tunnels of an entry (editor) and
//! connections that only carry tunnels. The forwarding itself is in
//! `relay_desktop_core::tunnel`.

use super::*;
use relay_desktop_core::tunnel::{self, Board, Direction, State as Tunneling, Tunnel};
use slint::Model;
use std::rc::Rc;
use std::time::Duration;

/// Connection without a terminal.
struct Only {
    input: tokio::sync::mpsc::UnboundedSender<ssh::Input>,
    state: &'static str,
    banner: String,
}

/// SSH connection that has tunnels: a terminal tab, or tunnels only.
struct Link {
    id: u64,
    entry: String,
    name: String,
    board: Board,
    only: Option<Only>,
    /// Failures already shown in the status bar.
    reported: Vec<bool>,
}

#[derive(Default)]
struct Panel {
    links: Vec<Link>,
    /// Entry whose next opening only carries its tunnels.
    only_next: Option<String>,
}

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::new(Panel::default());
    static ROWS: Rc<VecModel<TunRow>> = Rc::new(VecModel::default());
    static EDITS: Rc<VecModel<TunEdit>> = Rc::new(VecModel::default());
}

fn panel<R>(f: impl FnOnce(&mut Panel) -> R) -> R {
    PANEL.with(|p| f(&mut p.borrow_mut()))
}

pub fn install(ui: &AppWindow) -> slint::Timer {
    let g = ui.global::<Tun>();
    g.set_rows(ROWS.with(|m| m.clone()).into());
    g.set_edits(EDITS.with(|m| m.clone()).into());
    g.set_directions(strings(Direction::ALL.iter().map(|d| d.label().to_owned()).collect()));
    let w = ui.as_weak();
    g.on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &id);
        }
    });
    let w = ui.as_weak();
    g.on_row_act(move |what, link, index| {
        if let Some(ui) = w.upgrade() {
            row_act(&ui, &what, link as u64, index.max(0) as usize);
        }
    });
    g.on_set(|i, field, value| edit(i.max(0) as usize, &field, value));
    let w = ui.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        if let Some(ui) = w.upgrade() {
            tick(&ui);
        }
    });
    timer
}

// ---------- Connections ----------

/// Tunnels of a new terminal session, listed in the table.
pub fn board_for(id: u64, entry: &Entry) -> Board {
    let board = Board::new(tunnel::from_settings(&entry.settings), false);
    if !board.is_empty() {
        add(id, entry, board.clone(), None);
    }
    board
}

fn add(id: u64, entry: &Entry, board: Board, only: Option<Only>) {
    panel(|p| {
        p.links.push(Link {
            id,
            entry: entry.id.clone(),
            name: entry.name.clone(),
            board,
            only,
            reported: Vec::new(),
        })
    });
}

/// The entry being opened was asked for its tunnels only.
pub fn take_only(entry: &str) -> bool {
    panel(|p| p.only_next.take_if(|e| e == entry).is_some())
}

/// Opens every tunnel of the entry on a connection without a terminal.
pub fn open_only(ui: &AppWindow, entry: &Entry, c: SshCreds) {
    let opts = SshOptions::from_settings(&entry.settings);
    let board = Board::new(tunnel::from_settings(&entry.settings), true);
    let id = with(|s| {
        s.next_session += 1;
        s.next_session
    });
    let params = ssh::Params {
        host: entry.host.clone(),
        port: entry.port,
        username: c.username,
        password: c.password,
        private_key: c.private_key,
        passphrase: c.passphrase,
        known_hosts: settings::dir().join("known_hosts.json"),
        keepalive: opts.keepalive_secs(),
        agent: opts.agent,
        key_file: Some(opts.key_file.trim()).filter(|f| !f.is_empty()).map(PathBuf::from),
        prompter: Some(kbdint::prompter(ui, &entry.name)),
        tunnels: board.clone(),
        tunnels_only: true,
        router: crate::router_of(entry),
        ..Default::default()
    };
    let weak = ui.as_weak();
    let input = ssh::spawn(rt().handle(), params, move |ev| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            match ev {
                ssh::Event::Connected { .. } => changed(&ui, id, "connected", String::new()),
                ssh::Event::Closed(e) => changed(&ui, id, "closed", e.unwrap_or_default()),
                ssh::Event::KeyChanged(k) => host_key_changed(&ui, id, k),
                ssh::Event::Data(_) => {}
            }
        });
    });
    // A closed connection of the same entry is replaced.
    panel(|p| {
        p.links
            .retain(|l| l.entry != entry.id || l.only.as_ref().is_none_or(|o| o.state != "closed"))
    });
    let only = Only {
        input,
        state: "connecting",
        banner: String::new(),
    };
    add(id, entry, board, Some(only));
    ui.global::<Side>().set_page(2);
    ui.set_status(format!("Tunnels de « {} » : connexion à {}:{}…", entry.name, entry.host, entry.port).into());
    refresh(ui);
}

/// New state of a connection without a terminal.
fn changed(ui: &AppWindow, id: u64, state: &'static str, banner: String) {
    let name = panel(|p| {
        let l = p.links.iter_mut().find(|l| l.id == id)?;
        let only = l.only.as_mut()?;
        (only.state, only.banner) = (state, banner.clone());
        Some(l.name.clone())
    });
    // Closed by the user: already removed from the list.
    let Some(name) = name else { return };
    ui.set_status(
        match (state, banner.as_str()) {
            ("connected", _) => format!("Tunnels de « {name} » ouverts sans terminal"),
            (_, "") => format!("Tunnels de « {name} » fermés"),
            (_, why) => format!("Tunnels de « {name} » fermés : {why}"),
        }
        .into(),
    );
    refresh(ui);
}

/// Selected SSH entry with tunnels: id and name.
fn candidate() -> Option<(String, String)> {
    with(|s| {
        let Some(Sel::Entry(id)) = &s.current else { return None };
        let e = s.tree.entries.iter().find(|e| &e.id == id && e.kind == Kind::Ssh)?;
        (!tunnel::from_settings(&e.settings).is_empty()).then(|| (e.id.clone(), e.name.clone()))
    })
}

fn launch_only(ui: &AppWindow, entry: &str) {
    let open = panel(|p| {
        p.links
            .iter()
            .any(|l| l.entry == entry && l.only.as_ref().is_some_and(|o| o.state != "closed"))
    });
    if open {
        ui.global::<Side>().set_page(2);
        return ui.set_status("Les tunnels de cette entrée sont déjà ouverts sans terminal.".into());
    }
    panel(|p| p.only_next = Some(entry.to_owned()));
    launch(ui, entry, false);
}

// ---------- Table ----------

fn tick(ui: &AppWindow) {
    let open: Vec<u64> = with(|s| s.sessions.iter().map(|x| x.id).collect());
    // An opening that was cancelled must not turn a later one into tunnels only.
    let idle = !ui.get_busy() && ui.get_dialog().is_empty();
    let failure = panel(|p| {
        if idle {
            p.only_next = None;
        }
        p.links.retain(|l| l.only.is_some() || open.contains(&l.id));
        let mut last = None;
        for l in &mut p.links {
            let list = l.board.status();
            l.reported.resize(list.len(), false);
            for (s, seen) in list.iter().zip(&mut l.reported) {
                let failed = s.state == Tunneling::Failed;
                if failed && !*seen {
                    last = Some(format!("Tunnel « {} » ({}) : {}", s.tunnel.label(), l.name, s.error));
                }
                *seen = failed;
            }
        }
        last
    });
    if let Some(msg) = failure {
        ui.set_status(msg.into());
    }
    refresh(ui);
}

/// Updates the table in place (only what changed) while it is shown.
fn refresh(ui: &AppWindow) {
    if ui.global::<Side>().get_page() != 2 {
        return;
    }
    let name = candidate().map(|(_, n)| n).unwrap_or_default();
    ui.global::<Tun>().set_candidate(name.into());
    let states: std::collections::HashMap<u64, &'static str> = with(|s| s.sessions.iter().map(|x| (x.id, x.state)).collect());
    let rows: Vec<TunRow> = panel(|p| {
        p.links
            .iter()
            .flat_map(|l| {
                let state = l.only.as_ref().map(|o| o.state).or(states.get(&l.id).copied()).unwrap_or("closed");
                rows_of(l, state)
            })
            .collect()
    });
    ROWS.with(|m| {
        for (i, r) in rows.iter().enumerate() {
            match m.row_data(i) {
                Some(old) if old == *r => {}
                Some(_) => m.set_row_data(i, r.clone()),
                None => m.push(r.clone()),
            }
        }
        while m.row_count() > rows.len() {
            m.remove(m.row_count() - 1);
        }
    });
}

fn rows_of(l: &Link, state: &str) -> Vec<TunRow> {
    let connected = l.board.connected();
    let head = TunRow {
        header: true,
        link: l.id as i32,
        title: l.name.clone().into(),
        detail: format!(
            "{} · {}",
            if l.only.is_some() { "sans terminal" } else { "onglet SSH" },
            match state {
                "connected" => "connecté",
                "closed" => "fermé",
                _ => "connexion…",
            }
        )
        .into(),
        error: l.only.as_ref().map(|o| o.banner.clone()).unwrap_or_default().into(),
        state: match state {
            "connected" => 1,
            "closed" => 2,
            _ => 3,
        },
        only: l.only.is_some(),
        closed: state == "closed",
        ..Default::default()
    };
    let tunnels = l.board.status().into_iter().enumerate().map(|(i, s)| {
        let mut parts = Vec::new();
        if !s.tunnel.name.is_empty() {
            parts.push(s.tunnel.route(s.port));
        }
        parts.push(match s.state {
            Tunneling::Stopped => "arrêté".into(),
            Tunneling::Starting => "ouverture…".into(),
            Tunneling::Failed => "échec".into(),
            Tunneling::Active => format!("{} connexion(s) ouverte(s), {} au total", s.connections, s.total),
        });
        if s.sent + s.received > 0 {
            parts.push(format!("↑ {} ↓ {}", tunnel::size_text(s.sent), tunnel::size_text(s.received)));
        }
        let running = matches!(s.state, Tunneling::Active | Tunneling::Starting);
        TunRow {
            link: l.id as i32,
            index: i as i32,
            title: if s.tunnel.name.is_empty() {
                s.tunnel.route(s.port)
            } else {
                s.tunnel.name.clone()
            }
            .into(),
            detail: parts.join(" · ").into(),
            error: s.error.into(),
            state: match s.state {
                Tunneling::Stopped => 0,
                Tunneling::Active => 1,
                Tunneling::Failed => 2,
                Tunneling::Starting => 3,
            },
            can_start: connected && !running,
            can_stop: connected && running,
            web: s.state == Tunneling::Active && s.tunnel.web_url(s.port).is_some(),
            ..Default::default()
        }
    });
    std::iter::once(head).chain(tunnels).collect()
}

fn row_act(ui: &AppWindow, what: &str, link: u64, index: usize) {
    match what {
        "start" | "stop" => {
            panel(|p| {
                if let Some(l) = p.links.iter().find(|l| l.id == link) {
                    if what == "start" {
                        l.board.start(index);
                    } else {
                        l.board.stop(index);
                    }
                }
            });
            // The result is known a moment later.
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(150), move || {
                if let Some(ui) = weak.upgrade() {
                    tick(&ui);
                }
            });
        }
        "web" => {
            let url = panel(|p| {
                let l = p.links.iter().find(|l| l.id == link)?;
                let s = l.board.status().into_iter().nth(index)?;
                s.tunnel.web_url(s.port)
            });
            let Some(url) = url else { return };
            let opened = session::open(session::Target {
                kind: Kind::Web,
                host: String::new(),
                port: 0,
                url,
                username: String::new(),
                domain: String::new(),
                password: None,
            });
            ui.set_status(opened.unwrap_or_else(|e| e).into());
        }
        "close" => {
            let removed = panel(|p| {
                let i = p.links.iter().position(|l| l.id == link && l.only.is_some())?;
                Some(p.links.remove(i))
            });
            if let Some(l) = removed {
                if let Some(o) = l.only.filter(|o| o.state != "closed") {
                    let _ = o.input.send(ssh::Input::Close);
                    ui.set_status(format!("Tunnels de « {} » fermés", l.name).into());
                }
            }
            refresh(ui);
        }
        "reopen" => {
            if let Some(entry) = panel(|p| p.links.iter().find(|l| l.id == link).map(|l| l.entry.clone())) {
                launch_only(ui, &entry);
            }
        }
        _ => {}
    }
}

// ---------- Editor of an entry ----------

fn port_text(p: u16) -> SharedString {
    p.to_string().into()
}

fn direction(i: i32) -> Direction {
    Direction::ALL.get(i.max(0) as usize).copied().unwrap_or_default()
}

fn warning(row: &TunEdit) -> SharedString {
    Tunnel {
        direction: direction(row.dir),
        listen_host: row.listen_host.to_string(),
        ..Default::default()
    }
    .exposure()
    .unwrap_or_default()
    .into()
}

pub fn load_entry(e: &Entry) {
    let rows: Vec<TunEdit> = tunnel::from_settings(&e.settings)
        .into_iter()
        .map(|t| {
            let mut row = TunEdit {
                dir: Direction::ALL.iter().position(|d| *d == t.direction).unwrap_or(0) as i32,
                listen_host: t.listen_addr().into(),
                listen_port: port_text(t.listen_port),
                dest_port: if t.dest_port == 0 { "".into() } else { port_text(t.dest_port) },
                name: t.name.into(),
                dest_host: t.dest_host.into(),
                auto: t.auto,
                ..Default::default()
            };
            row.warning = warning(&row);
            row
        })
        .collect();
    EDITS.with(|m| m.set_vec(rows));
}

fn edit(i: usize, field: &str, value: SharedString) {
    EDITS.with(|m| {
        let Some(mut row) = m.row_data(i) else { return };
        match field {
            "dir" => row.dir = value.parse().unwrap_or(0),
            "name" => row.name = value,
            "listen-host" => row.listen_host = value,
            "listen-port" => row.listen_port = value,
            "dest-host" => row.dest_host = value,
            "dest-port" => row.dest_port = value,
            "auto" => row.auto = !value.is_empty(),
            _ => return,
        }
        row.warning = warning(&row);
        m.set_row_data(i, row);
    });
}

/// Writes the tunnels of the editor into the entry settings.
pub fn store_entry(ui: &AppWindow, e: &mut Entry) -> Result<(), String> {
    let rows: Vec<TunEdit> = EDITS.with(|m| m.iter().collect());
    let port = |text: &str, what: &str, row: usize| -> Result<u16, String> {
        text.trim()
            .parse()
            .map_err(|_| format!("Tunnel {} : {what} attendu, un nombre jusqu'à 65535.", row + 1))
    };
    let list = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let direction = direction(r.dir);
            Ok(Tunnel {
                direction,
                name: r.name.to_string(),
                listen_host: r.listen_host.to_string(),
                listen_port: port(&r.listen_port, "port d'écoute (0 = automatique)", i)?,
                dest_host: r.dest_host.to_string(),
                dest_port: if direction == Direction::Dynamic {
                    0
                } else {
                    port(&r.dest_port, "port de destination", i)?
                },
                auto: r.auto,
            })
        })
        .collect::<Result<Vec<_>, String>>();
    list.and_then(|l| tunnel::apply(&mut e.settings, &l))
        .inspect_err(|_| ui.set_e_section(3))
}

/// Actions "tunnels…" (ribbon, menu, panel) and "tun-…" (editor); false for others.
pub fn act(ui: &AppWindow, id: &str) -> bool {
    match id {
        "tunnels" => {
            let g = ui.global::<Side>();
            g.set_page(if g.get_page() == 2 { 0 } else { 2 });
            refresh(ui);
        }
        "tunnels-only" => match candidate() {
            Some((id, _)) => launch_only(ui, &id),
            None => ui.set_status("Aucun tunnel sur cette entrée SSH : ajoutez-en dans Modifier → Tunnels.".into()),
        },
        "tun-add" => EDITS.with(|m| {
            m.push(TunEdit {
                listen_host: "127.0.0.1".into(),
                auto: true,
                ..Default::default()
            })
        }),
        _ => {
            let Some(i) = id.strip_prefix("tun-del:").and_then(|i| i.parse::<usize>().ok()) else {
                return false;
            };
            // A new list: the fields of the next rows must be rebuilt.
            EDITS.with(|m| {
                let mut rows: Vec<TunEdit> = m.iter().collect();
                if i < rows.len() {
                    rows.remove(i);
                }
                m.set_vec(rows);
            });
        }
    }
    true
}
