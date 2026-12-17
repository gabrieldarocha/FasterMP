//! sixm's console as egui draws it, laid out as FiveM's is: across the top
//! of the screen, each line tagged with where it came from, a command line
//! at the bottom that suggests commands as they are typed.
//!
//! **Enter** runs the line, **Up/Down** go through what was run, **Tab**
//! takes the suggestion, the wheel and **Page Up/Down** scroll. Text in
//! the box and in the lines (dragged over) copies with **Ctrl+C**.

use sixm_egui::egui::{self, Color32, RichText};

use super::browser::{DIM, LIME, LINE, PANEL2};

/// The longest line typed.
const MAX_INPUT: usize = 300;
/// Suggestions shown under the command line.
const SUGGESTIONS: usize = 8;

/// A line of the console.
pub struct Shown {
    /// Where it came from: `sixm`, `net`, a resource's name, `command`.
    pub channel: String,
    pub text: String,
    pub colour: [u8; 3],
}

/// What `console` knows this frame.
pub struct View<'a> {
    pub lines: &'a [Shown],
    /// Lines run, oldest first.
    pub ran: &'a [String],
    /// Every command and how it is used.
    pub commands: &'a [(String, String)],
    pub close_key: &'a str,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Run(String),
    Clear,
}

#[derive(Default)]
pub struct State {
    input: String,
    filter: String,
    /// Where Up/Down are in what was run (None: the line being typed).
    recall: Option<usize>,
    /// The line being typed before Up was pressed.
    draft: String,
    /// The suggestion Tab takes.
    pick: usize,
}

/// A channel's colour: always the same for the same name.
fn channel_colour(channel: &str) -> Color32 {
    match channel {
        "sixm" => LIME,
        "command" => Color32::from_rgb(230, 230, 235),
        "net" => Color32::from_rgb(120, 190, 255),
        "resources" => Color32::from_rgb(190, 150, 255),
        _ => {
            let hash = channel.bytes().fold(2_166_136_261u32, |h, b| {
                (h ^ u32::from(b)).wrapping_mul(16_777_619)
            });
            egui::ecolor::Hsva::new((hash % 360) as f32 / 360.0, 0.45, 0.95, 1.0).into()
        }
    }
}

/// The commands whose name starts with what is typed, while only the name is.
pub fn suggestions<'a>(commands: &'a [(String, String)], typed: &str) -> Vec<&'a (String, String)> {
    let typed = typed.trim_start().trim_start_matches('/');
    if typed.is_empty() || typed.contains(' ') {
        return Vec::new();
    }
    let typed = typed.to_ascii_lowercase();
    let mut found: Vec<_> = commands
        .iter()
        .filter(|(name, _)| name.starts_with(&typed))
        .collect();
    found.dedup_by(|a, b| a.0 == b.0);
    found.truncate(SUGGESTIONS);
    found
}

/// Puts the text cursor at the end of the box `id`.
fn cursor_to_end(ctx: &egui::Context, id: egui::Id, text: &str) {
    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
        let end = egui::text::CCursor::new(text.chars().count());
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(end)));
        state.store(ctx, id);
    }
}

impl State {
    pub fn show(&mut self, ui: &mut egui::Ui, view: &View, actions: &mut Vec<Action>) {
        let screen = ui.max_rect();
        let height = (screen.height() * 0.45).clamp(260.0, screen.height() - 40.0);
        let rect = egui::Rect::from_min_size(screen.min, egui::vec2(screen.width(), height));
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(9, 11, 14, 232));
        painter.hline(rect.x_range(), rect.bottom(), egui::Stroke::new(2.0, LIME));

        let input_id = egui::Id::unique("sixm-console-input");
        let filter_focused = ui
            .ctx()
            .memory(|m| m.focused().is_some_and(|f| f != input_id));

        // Keys the command line uses, taken before its box sees them (Tab
        // would leave the box, Up and Down move inside it).
        let (tab, up, down, page_up, page_down) = if filter_focused {
            (false, false, false, false, false)
        } else {
            ui.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Tab),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::PageUp),
                    i.key_pressed(egui::Key::PageDown),
                )
            })
        };
        let found = suggestions(view.commands, &self.input);
        if tab && !found.is_empty() {
            let (name, _) = found[self.pick.min(found.len() - 1)];
            self.input = format!("{name} ");
            self.pick = 0;
            cursor_to_end(ui.ctx(), input_id, &self.input);
        }
        if up && !view.ran.is_empty() {
            let at = match self.recall {
                None => {
                    self.draft = self.input.clone();
                    view.ran.len() - 1
                }
                Some(i) => i.saturating_sub(1),
            };
            self.recall = Some(at);
            self.input = view.ran[at].clone();
            cursor_to_end(ui.ctx(), input_id, &self.input);
        }
        if down && let Some(i) = self.recall {
            if i + 1 < view.ran.len() {
                self.recall = Some(i + 1);
                self.input = view.ran[i + 1].clone();
            } else {
                self.recall = None;
                self.input = std::mem::take(&mut self.draft);
            }
            cursor_to_end(ui.ctx(), input_id, &self.input);
        }

        super::browser::region(ui, rect.shrink2(egui::vec2(14.0, 8.0)), |ui| {
            // The title bar.
            ui.horizontal(|ui| {
                ui.label(RichText::new("FasterMP").strong().color(LIME));
                ui.label(RichText::new("console").strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} or Esc to close", view.close_key)).color(DIM),
                    );
                    if ui.button("Clear").clicked() {
                        actions.push(Action::Clear);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("Filter")
                            .desired_width(200.0),
                    );
                });
            });
            ui.add_space(2.0);

            // The lines.
            let mono = egui::TextStyle::Monospace.resolve(ui.style());
            let tag_width = 14;
            let log_height = ui.available_height() - 40.0;
            let filter = self.filter.to_lowercase();
            let mut area = egui::ScrollArea::vertical()
                .id_salt("console-lines")
                .max_height(log_height)
                .auto_shrink([false, false])
                .stick_to_bottom(true);
            if page_up || page_down {
                let step = log_height * 0.8 * if page_up { -1.0 } else { 1.0 };
                let offset = egui::scroll_area::State::load(
                    ui.ctx(),
                    ui.make_persistent_id("console-lines"),
                )
                .map_or(0.0, |s| s.clamped_offset().y);
                area = area.vertical_scroll_offset((offset + step).max(0.0));
            }
            area.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                for line in view.lines.iter().filter(|l| {
                    filter.is_empty()
                        || l.text.to_lowercase().contains(&filter)
                        || l.channel.to_lowercase().contains(&filter)
                }) {
                    let mut job = egui::text::LayoutJob::default();
                    let tag: String = line.channel.chars().take(tag_width).collect();
                    job.append(
                        &format!("[{tag:>tag_width$}] "),
                        0.0,
                        egui::TextFormat::simple(mono.clone(), channel_colour(&line.channel)),
                    );
                    let [r, g, b] = line.colour;
                    job.append(
                        &line.text,
                        0.0,
                        egui::TextFormat::simple(mono.clone(), Color32::from_rgb(r, g, b)),
                    );
                    job.wrap.max_width = ui.available_width();
                    ui.label(job);
                }
            });

            // The command line.
            ui.add_space(4.0);
            let frame = egui::Frame::new()
                .fill(PANEL2)
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(8, 5));
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(">").monospace().strong().color(LIME));
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.input)
                            .id(input_id)
                            .font(egui::TextStyle::Monospace)
                            .frame(egui::Frame::NONE)
                            .char_limit(MAX_INPUT)
                            .hint_text("Type a command: help lists them")
                            .desired_width(f32::INFINITY)
                            // Tab completes here: it does not move to another box.
                            .event_filter(egui::EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: false,
                            }),
                    );
                    if edit.changed() {
                        self.recall = None;
                        self.pick = 0;
                    }
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let line = std::mem::take(&mut self.input);
                        self.recall = None;
                        if !line.trim().is_empty() {
                            actions.push(Action::Run(line));
                        }
                    }
                    // Only while no box has it: asked again, the box would
                    // lose its hold on Up, Down and Tab, and Up would move
                    // to the filter.
                    if ui.ctx().memory(|m| m.focused().is_none()) {
                        edit.request_focus();
                    }
                });
            });
        });

        // The suggestions, under the console like FiveM's.
        let found = suggestions(view.commands, &self.input);
        if !found.is_empty() {
            let at = egui::pos2(rect.left() + 14.0, rect.bottom() + 4.0);
            egui::Area::new(egui::Id::unique("sixm-console-suggestions"))
                .fixed_pos(at)
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(9, 11, 14, 240))
                        .stroke(egui::Stroke::new(1.0, LINE))
                        .corner_radius(4.0)
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            for (i, (name, usage)) in found.iter().enumerate() {
                                let chosen = i == self.pick.min(found.len() - 1);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(name.as_str()).monospace().color(if chosen {
                                            LIME
                                        } else {
                                            Color32::WHITE
                                        }),
                                    );
                                    if !usage.is_empty() {
                                        ui.label(
                                            RichText::new(usage.as_str()).monospace().color(DIM),
                                        );
                                    }
                                });
                            }
                            ui.label(RichText::new("Tab to complete").small().color(DIM));
                        });
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_in_the_help_can_be_suggested() {
        let all = crate::commands();
        for name in [
            "menu", "connect", "servers", "join", "name", "ui", "voice", "tp", "bind", "console",
        ] {
            assert!(
                all.iter().any(|(n, _)| n == name),
                "{name} missing from {all:?}"
            );
        }
        assert!(all.iter().all(|(n, _)| !n.is_empty() && !n.contains(' ')));
        assert_eq!(
            all.iter().find(|(n, _)| n == "ui").unwrap().1,
            "size [percent]"
        );
    }

    /// One frame of the console with `keys` pressed (and let go).
    fn frame(ctx: &egui::Context, state: &mut State, view: &View, keys: &[egui::Key]) {
        let mut events = Vec::new();
        for &key in keys {
            for pressed in [true, false] {
                events.push(egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1920.0, 1080.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| state.show(ui, view, &mut Vec::new()));
        // Nothing is drawn here.
        output.textures_delta.clear();
    }

    #[test]
    fn up_goes_back_through_what_was_run_and_stays_in_the_command_line() {
        let ran = ["first".to_owned(), "second".to_owned(), "third".to_owned()];
        let view = View {
            lines: &[],
            ran: &ran,
            commands: &[],
            close_key: "F9",
        };
        let ctx = egui::Context::default();
        let mut state = State::default();
        // The command line takes the keys once it has them.
        for _ in 0..3 {
            frame(&ctx, &mut state, &view, &[]);
        }
        frame(&ctx, &mut state, &view, &[egui::Key::ArrowUp]);
        assert_eq!(state.input, "third");
        frame(&ctx, &mut state, &view, &[egui::Key::ArrowUp]);
        assert_eq!(state.input, "second", "Up did not move to the filter");
        frame(&ctx, &mut state, &view, &[egui::Key::ArrowUp]);
        assert_eq!(state.input, "first");
        frame(&ctx, &mut state, &view, &[egui::Key::ArrowDown]);
        assert_eq!(state.input, "second");
        assert!(state.filter.is_empty());
    }

    #[test]
    fn commands_are_suggested_while_their_name_is_typed() {
        let commands: Vec<(String, String)> = [
            "servers",
            "join <n>",
            "join <host:port> <fingerprint>",
            "name [n]",
            "nui [status|release]",
        ]
        .iter()
        .map(|c| {
            let (name, usage) = c.split_once(' ').unwrap_or((c, ""));
            (name.to_owned(), usage.to_owned())
        })
        .collect();
        let names = |typed: &str| {
            suggestions(&commands, typed)
                .iter()
                .map(|c| c.0.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("n"), ["name", "nui"]);
        assert_eq!(
            names("/JO"),
            ["join"],
            "one row for a command with two forms"
        );
        assert!(names("").is_empty());
        assert!(names("join 1").is_empty(), "not once the name is done");
        assert!(names("zzz").is_empty());
        assert_eq!(channel_colour("chat"), channel_colour("chat"));
    }
}
