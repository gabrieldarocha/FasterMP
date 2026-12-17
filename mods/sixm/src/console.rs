//! sixm's console (F9), as FiveM has one beside its chat: sixm's own
//! commands in the game, before and after joining a server: `servers`,
//! `join 1`, `name ...`, `players`, `resources`, `help`. It shows sixm's
//! messages and the server's resources' (their prints and errors).
//!
//! **F9** opens and closes it, **Enter** runs the line, **Esc** closes,
//! **Up/Down** go through what was run, **Page Up/Down** scroll. While it is
//! open the game and the resources get no keys. The chat is not here: it
//! is a resource the server sends (`resources`).
//!
//! The console is sixm's alone: server scripts can't write to its command
//! line or run its commands.

use std::collections::VecDeque;
use std::sync::Mutex;

use larp_mod_api::{Band, Mod, Panel, Surface, Tone, vk};

use crate::keys;

/// The console's width in characters.
const COLUMNS: u16 = 70;
/// Lines kept to scroll back through.
const KEEP: usize = 300;
/// Rows of lines shown while open.
const ROWS: usize = 16;
/// Lines run kept for Up/Down.
const RECALL: usize = 50;
/// The longest line typed.
const MAX_INPUT: usize = 300;

/// A line: where it came from, and its pieces, each with a colour.
struct Line {
    channel: String,
    pieces: Vec<(String, Tone)>,
}

struct Console {
    lines: VecDeque<Line>,
    open: bool,
    input: Vec<char>,
    ran: Vec<String>,
    /// Where Up/Down are in `ran` (None: the line being typed).
    recall: Option<usize>,
    /// The line being typed before Up was pressed.
    draft: Vec<char>,
    /// Rows scrolled back from the newest.
    scroll: usize,
    /// A line typed, to run at the end of the tick.
    run: Option<String>,
    shown: bool,
    native_only: bool,
    line_rev: u64,
    /// Drawn with egui (`ui`) this tick.
    egui: bool,
}

static CONSOLE: Mutex<Console> = Mutex::new(Console {
    lines: VecDeque::new(),
    open: false,
    input: Vec::new(),
    ran: Vec::new(),
    recall: None,
    draft: Vec::new(),
    scroll: 0,
    run: None,
    shown: false,
    native_only: false,
    line_rev: 0,
    egui: false,
});

fn console() -> std::sync::MutexGuard<'static, Console> {
    CONSOLE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_open() -> bool {
    console().open
}

/// A line for the console (each of `text`'s lines), from sixm itself.
pub fn line(m: &Mod, text: &str, tone: Tone) {
    line_from(m, "sixm", text, tone);
}

/// A line for the console from `channel` (`net`, a resource's name, ...).
pub fn line_from(_m: &Mod, channel: &str, text: &str, tone: Tone) {
    let mut c = console();
    c.line_rev = c.line_rev.wrapping_add(1);
    for l in text.lines() {
        c.lines.push_back(Line {
            channel: channel.to_owned(),
            pieces: vec![(l.to_owned(), tone)],
        });
    }
    while c.lines.len() > KEEP {
        c.lines.pop_front();
    }
}

/// What was typed this tick while open (from the resources' input share).
pub fn typed(_m: &Mod, text: &str) {
    let mut c = console();
    if c.egui {
        drop(c);
        return crate::ui::typed(text);
    }
    for ch in text.chars() {
        match ch {
            '\r' => {
                let l: String = c.input.drain(..).collect();
                c.run = Some(l);
                c.recall = None;
            }
            '\u{1b}' => c.open = false,
            '\u{8}' => {
                c.input.pop();
            }
            ch if !ch.is_control() && c.input.len() < MAX_INPUT => c.input.push(ch),
            _ => {}
        }
    }
}

/// Once a tick: F9 and the keys, a line to run, drawing.
pub fn focus(m: &Mod) {
    let mut c = console();
    // Fixed recovery even when the regular console shortcut was rebound.
    if m.key_down(vk::CTRL) && m.key_down(vk::SHIFT) && m.key_pressed(vk::F8) {
        c.open = true;
        c.native_only = true;
        c.scroll = 0;
    } else if crate::menu::choosing_keys() || (!c.open && crate::resources::resource_typing()) {
        // F9 pressed there is F9 being bound; in a chat box, a key typed.
    } else if keys::pressed(m, keys::Action::Console) {
        c.native_only = false;
        c.open = !c.open;
        c.scroll = 0;
        if c.open {
            // The console's key over the browser switches to the console.
            drop(c);
            crate::menu::give_way_to_console(m);
            return;
        }
    } else if c.open && (m.key_pressed(vk::ESCAPE) || keys::pressed(m, keys::Action::Back)) {
        c.open = false;
    }
}

pub fn tick(m: &Mod) {
    crate::console_ui::prewarm(m);
    let run = {
        let mut c = console();
        if c.open && !c.egui && !keys::pressed(m, keys::Action::Console) {
            if keys::pressed(m, keys::Action::Up) && !c.ran.is_empty() {
                let at = match c.recall {
                    None => {
                        c.draft = c.input.clone();
                        c.ran.len() - 1
                    }
                    Some(i) => i.saturating_sub(1),
                };
                c.recall = Some(at);
                c.input = c.ran[at].chars().collect();
            }
            if keys::pressed(m, keys::Action::Down)
                && let Some(i) = c.recall
            {
                if i + 1 < c.ran.len() {
                    c.recall = Some(i + 1);
                    c.input = c.ran[i + 1].chars().collect();
                } else {
                    c.recall = None;
                    c.input = std::mem::take(&mut c.draft);
                }
            }
            if keys::pressed(m, keys::Action::PageUp) {
                c.scroll += 5;
            }
            if keys::pressed(m, keys::Action::PageDown) {
                c.scroll = c.scroll.saturating_sub(5);
            }
        }
        if c.open && !c.egui && c.run.is_none() && keys::pressed(m, keys::Action::Accept) {
            c.run = Some(c.input.drain(..).collect());
        }
        c.run.take()
    };
    if let Some(l) = run
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.trim_start_matches('/').is_empty())
    {
        run_line(m, &l);
    }
    draw(m);
}

/// Whose a typed line is, and the line without its slash. As in the docs: with
/// a slash it is the server's, as in the chat (a server's `/car` is not our
/// `car`). Off a server there is only us.
fn whose(line: &str, on_server: bool) -> (bool, &str) {
    let bare = line.trim_start_matches('/');
    (on_server && bare.len() < line.len(), bare)
}

/// Moving the player is ours when no resource has a `/tp`, whatever the slash
/// or the capitals: [`crate::command`] looks at what the server allows first,
/// and a resource's `execute` doesn't.
fn moves(line: &str, server_tp: bool) -> Option<String> {
    // The words as `execute` takes them: "/ tp 3" is one too.
    let mut words = line.split_whitespace();
    let tp = !server_tp && words.next().is_some_and(|name| name.eq_ignore_ascii_case("tp"));
    tp.then(|| format!("tp {}", words.collect::<Vec<_>>().join(" ")))
}

/// Runs a sixm command, or a server's: one with a slash, and one that is none
/// of ours (also `mod sixm console <line>` from outside).
pub fn run_line(m: &Mod, l: &str) {
    {
        let mut c = console();
        if c.ran.last().map(String::as_str) != Some(l) {
            c.ran.push(l.to_owned());
            if c.ran.len() > RECALL {
                c.ran.remove(0);
            }
        }
    }
    line_from(m, "command", &format!("> {l}"), Tone::Accent);
    let on_server = crate::net::view().is_some();
    let (servers, bare) = whose(l, on_server);
    let ours = moves(bare, crate::resources::takes_tp());
    let (servers, bare) = ours.as_deref().map_or((servers, bare), |tp| (false, tp));
    if !servers && let Some(answer) = crate::street::local(bare) {
        line(m, &answer, Tone::Value);
        return;
    }
    let name = bare.split_whitespace().next().unwrap_or_default();
    let answer = if servers { Err(crate::unknown(name)) } else { crate::command(m, bare) };
    match answer {
        Ok(answer) => line(m, &answer, Tone::Value),
        // As typed in the chat: its answer comes where the server sends it.
        Err(e) if on_server && e == crate::unknown(name) => crate::resources::execute_line(bare),
        Err(e) => line(m, &format!("error: {e}"), Tone::Warn),
    }
}

fn web_frame(c: &Console, scroll: usize, input: &str, close_key: &str) -> serde_json::Value {
    use serde_json::{Value, json};
    let tail = c.lines.len().saturating_sub(scroll);
    let rows = c
        .lines
        .iter()
        .skip(tail.saturating_sub(40))
        .take(tail.min(40))
        .map(|line| {
            let mut budget = 380usize;
            line.pieces
                .iter()
                .map(|(line, tone)| {
                    let mut text = String::new();
                    for ch in line.chars().filter(|c| !c.is_control() || *c == '\t') {
                        let len = ch.len_utf8() + usize::from(matches!(ch, '"' | '\\' | '\t'));
                        if len > budget {
                            break;
                        }
                        budget -= len;
                        text.push(ch);
                    }
                    let tone = match tone {
                        Tone::Text => json!("text"),
                        Tone::Heading => json!("heading"),
                        Tone::Dim => json!("dim"),
                        Tone::Value => json!("value"),
                        Tone::Good => json!("good"),
                        Tone::Warn => json!("warn"),
                        Tone::Accent => json!("accent"),
                        Tone::Rgb(r, g, b) => json!([r, g, b]),
                    };
                    json!({"text":text,"tone":tone})
                })
                .collect::<Vec<Value>>()
        })
        .collect::<Vec<_>>();
    json!({"type":"sixm-console-frame","rows":rows,"input":input,"closeKey":close_key,"scroll":scroll})
}

/// The console drawn with egui, FiveM's way; false where egui is not in use.
fn draw_egui(m: &Mod) -> bool {
    let (lines, ran) = {
        let c = console();
        if !c.open || c.native_only || !crate::ui::usable(m) {
            return false;
        }
        let lines: Vec<crate::ui::console::Shown> = c
            .lines
            .iter()
            .map(|l| crate::ui::console::Shown {
                channel: l.channel.clone(),
                text: l.pieces.iter().map(|(t, _)| t.as_str()).collect(),
                colour: crate::menu::rgb(l.pieces.first().map_or(Tone::Text, |p| p.1)),
            })
            .collect();
        (lines, c.ran.clone())
    };
    let commands = crate::commands();
    let close_key = keys::name(m, keys::Action::Console);
    let view = crate::ui::console::View {
        lines: &lines,
        ran: &ran,
        commands: &commands,
        close_key: &close_key,
    };
    let actions = crate::ui::console(m, &view);
    {
        let mut c = console();
        if !c.egui {
            c.egui = true;
            crate::console_ui::hide();
            if c.shown {
                m.hide_panel(Surface::Hud);
                c.shown = false;
            }
        }
    }
    for action in actions {
        match action {
            crate::ui::console::Action::Run(l) => {
                let l = l.trim().to_owned();
                if !l.trim_start_matches('/').is_empty() {
                    run_line(m, &l);
                }
            }
            crate::ui::console::Action::Clear => {
                let mut c = console();
                c.lines.clear();
                c.line_rev = c.line_rev.wrapping_add(1);
            }
        }
    }
    true
}

fn draw(m: &Mod) {
    if draw_egui(m) {
        return;
    }
    let mut c = console();
    // Closed: what else is drawn this tick (the browser F8 opened) stays;
    // with nothing, `ui::end_tick` takes the frame away.
    c.egui = false;
    if !c.open {
        crate::console_ui::hide();
        if c.shown {
            m.hide_panel(Surface::Hud);
            c.shown = false;
        }
        return;
    }
    let web_scroll = c.scroll.min(c.lines.len().saturating_sub(1));
    let input: String = c.input.iter().collect();
    let close_key = keys::name(m, keys::Action::Console);
    let stamp = (c.line_rev, web_scroll, input.clone(), close_key.clone());
    if !c.native_only
        && crate::console_ui::show(stamp, || web_frame(&c, web_scroll, &input, &close_key))
    {
        if c.shown {
            m.hide_panel(Surface::Hud);
            c.shown = false;
        }
        return;
    }
    crate::console_ui::hide();
    let width = usize::from(COLUMNS);
    let all: Vec<Vec<(u16, String, Tone)>> = c
        .lines
        .iter()
        .flat_map(|l| rows(&l.pieces, width))
        .collect();
    let scroll = c.scroll.min(all.len().saturating_sub(ROWS));
    let end = all.len() - scroll;
    let start = end.saturating_sub(ROWS);
    let mut panel = Panel::new(COLUMNS);
    let more = if scroll > 0 {
        format!("  ({scroll} rows back)")
    } else {
        String::new()
    };
    panel.row(
        Band::Title,
        [
            (0, format!("sixm console{more}"), Tone::Heading),
            (
                COLUMNS - 22,
                format!("help  Enter  {}/Esc", keys::name(m, keys::Action::Console)),
                Tone::Dim,
            ),
        ],
    );
    for r in &all[start..end] {
        panel.row(Band::Plain, r.clone());
    }
    let room = width.saturating_sub(3);
    let shown: String = c
        .input
        .iter()
        .skip(c.input.len().saturating_sub(room))
        .collect();
    let cursor = if (m.seconds() * 2.0) as i64 % 2 == 0 {
        "_"
    } else {
        " "
    };
    panel.row(
        Band::Selected,
        [
            (0, "> ".into(), Tone::Accent),
            (2, format!("{shown}{cursor}"), Tone::Heading),
        ],
    );
    m.show_panel(Surface::Hud, &panel);
    c.shown = true;
}

/// Closes the console and takes its panel down (sixm unloading).
pub fn unload(m: &Mod) {
    crate::console_ui::unload();
    let mut c = console();
    c.open = false;
    if c.shown {
        m.hide_panel(Surface::Hud);
        c.shown = false;
    }
}

/// Opens or closes it (`mod sixm console open|close`, for tests).
pub fn set_open(on: bool) {
    let mut c = console();
    c.open = on;
    c.native_only = false;
}

/// The console's last lines as text.
pub fn report() -> String {
    let c = console();
    let lines: Vec<String> = c
        .lines
        .iter()
        .rev()
        .take(20)
        .rev()
        .map(|l| l.pieces.iter().map(|(t, _)| t.as_str()).collect())
        .collect();
    format!(
        "console {} ({} lines)\n{}",
        if c.open { "open" } else { "closed" },
        c.lines.len(),
        lines.join("\n")
    )
}

/// The pieces of a line laid out in rows of `width` characters (breaking
/// at spaces where it can), each row as spans (column, text, colour).
/// Rows after the first are indented by two.
fn rows(pieces: &[(String, Tone)], width: usize) -> Vec<Vec<(u16, String, Tone)>> {
    let cells: Vec<(char, Tone)> = pieces
        .iter()
        .flat_map(|(t, tone)| t.chars().map(move |c| (c, *tone)))
        .collect();
    let mut out = Vec::new();
    let mut at = 0;
    let mut first = true;
    while at < cells.len() || first {
        let indent = if first { 0 } else { 2 };
        let room = width.saturating_sub(indent).max(1);
        let mut end = (at + room).min(cells.len());
        if end < cells.len()
            && let Some(space) = cells[at..end].iter().rposition(|(c, _)| *c == ' ')
            && space > room / 3
        {
            end = at + space + 1;
        }
        let mut spans: Vec<(u16, String, Tone)> = Vec::new();
        for (i, (c, tone)) in cells[at..end].iter().enumerate() {
            match spans.last_mut() {
                Some(last) if last.2 == *tone => last.1.push(*c),
                _ => spans.push(((indent + i) as u16, c.to_string(), *tone)),
            }
        }
        out.push(spans);
        at = end;
        first = false;
        // A line skips the spaces it broke at.
        while at < cells.len() && cells[at].0 == ' ' && end != at + 1 {
            at += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_goes_by_the_consoles_own_rules_unless_a_resource_has_it() {
        for typed in ["tp 3", "TP 3", "Tp  3 ", " tp 3", "\ttp 3"] {
            assert_eq!(moves(typed, false).as_deref(), Some("tp 3"), "{typed}");
            assert_eq!(moves(typed, true), None, "a resource's /tp has its own rules");
        }
        assert_eq!(moves("tp", false).as_deref(), Some("tp "));
        for other in ["tpto 3", "players", "t p", ""] {
            assert_eq!(moves(other, false), None, "{other}");
        }
    }

    #[test]
    fn a_slash_is_the_servers_and_off_a_server_there_is_only_us() {
        assert_eq!(whose("/car comet", true), (true, "car comet"));
        assert_eq!(whose("car comet", true), (false, "car comet"));
        assert_eq!(whose("/connect 1.2.3.4", false), (false, "connect 1.2.3.4"));
    }

    fn text(row: &[(u16, String, Tone)]) -> String {
        let mut s = String::new();
        for (col, t, _) in row {
            while s.len() < *col as usize {
                s.push(' ');
            }
            s.push_str(t);
        }
        s
    }

    #[test]
    fn lines_wrap_at_spaces_and_indent() {
        let pieces = vec![
            ("bob: ".to_owned(), Tone::Accent),
            ("one two three four five six".to_owned(), Tone::Text),
        ];
        let r = rows(&pieces, 16);
        let t: Vec<String> = r.iter().map(|r| text(r)).collect();
        assert_eq!(t, vec!["bob: one two ", "  three four ", "  five six"]);
        assert_eq!(
            r[0][0],
            (0, "bob: ".to_owned(), Tone::Accent),
            "the name keeps its colour"
        );
        assert!(t.iter().all(|l| l.len() <= 16));
    }

    #[test]
    fn a_long_word_is_cut() {
        let r = rows(&[("x".repeat(40), Tone::Text)], 16);
        assert_eq!(r.len(), 3);
        assert_eq!(text(&r[0]).len(), 16);
    }

    #[test]
    fn an_empty_line_is_one_row() {
        assert_eq!(rows(&[], 16).len(), 1);
    }
}
