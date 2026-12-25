//! **The transcript's rows, drawn.**
//!
//! A row of the transcript's model (`super::model`) as widgets: built when
//! the list brings the row on screen, and dropped when it leaves. Every
//! builder here is a function of the row's data and nothing else, so a
//! row drawn again is the row it was; and each is cheap, because a step's
//! content — a diff, a command's output — is built only when the step is
//! opened onto it.

use std::rc::Rc;

use adw::prelude::*;
use agent_client_protocol::v1::schema::{
    ContentBlock, ImageContent, PlanEntryStatus, ToolCallContent,
};

use super::model::{
    Answer, Answered, Asked, Delivery, Dot, KeptCard, Kind, PlanCard, Rail, Row, RowId, Step, Task,
    Thought, User,
};
use super::subagents::State;
use super::*;

/// A row's widgets, and what a change to its row can patch in place
/// rather than build again.
pub(super) struct RowView {
    pub widget: gtk::Widget,
    /// The row as it was built, which a change is told apart from.
    shown: Row,
    /// Its line's segments above and below its dot, for a row on the rail.
    pub(super) lines: Option<super::rail::Rail>,
    /// An answer's document, which every change to the answer — its text
    /// growing, its end, its being shown whole — is drawn into in place.
    answer: Option<Rc<AnswerView>>,
    /// A subagent's launch's line, which its progress is said into in
    /// place.
    launch: Option<Rc<LaunchLine>>,
}

/// The one dim line a subagent's launch wears: what it is, how many steps
/// it has taken, and the one it is on. A subagent at work changes it with
/// every step, hundreds of them, so a change is said into the same label
/// and drawn once a frame, never by building the row again.
pub(super) struct LaunchLine {
    label: gtk::Label,
    pending: RefCell<Option<String>>,
    queued: Cell<bool>,
}

impl LaunchLine {
    fn say(self: &Rc<Self>, text: String) {
        *self.pending.borrow_mut() = Some(text);
        if self.queued.replace(true) {
            return;
        }
        let line = Rc::downgrade(self);
        self.label.add_tick_callback(move |_, _| {
            if let Some(line) = line.upgrade() {
                line.queued.set(false);
                if let Some(text) = line.pending.borrow_mut().take() {
                    if line.label.label() != text {
                        line.label.set_label(&text);
                    }
                }
            }
            glib::ControlFlow::Break
        });
    }
}

/// An answer's drawing: its Markdown, drawn as it streams without what is
/// drawn moving (`markdown_view::Incremental`), and under it the line that
/// opens the whole of a long one.
pub(super) struct AnswerView {
    body: gtk::Box,
    doc: crate::markdown_view::Incremental,
    more: gtk::Box,
    /// What the more line says now: the lines it hides, and whether the
    /// answer has ended, when the document it opens is the whole of it.
    more_for: Cell<Option<(usize, bool)>>,
    /// Text waiting to be drawn, and whether a frame's drawing is asked
    /// for: a stream is hundreds of updates, each a few words, and they are
    /// drawn once a frame.
    /// The head to draw, and the whole answer when the head is less.
    pending: RefCell<Option<(String, Option<String>)>>,
    queued: Cell<bool>,
    /// Drawn at least once: a row built, or bound as the list scrolls to
    /// it, shows its text at once; only the updates after wait a frame.
    drawn: Cell<bool>,
    /// The whole answer as it stands, which its more line opens: read when
    /// the line is clicked, since the line is said anew only when what it
    /// hides changes, and a stream's last words often add no line (a
    /// response opened from it ended mid-word, 2026-12-06).
    text: RefCell<String>,
}

/// A row's piece of the rail, as [`ChatPane::on_rail`] built it.
struct Railed {
    row: gtk::Box,
    rail: super::rail::Rail,
}

/// What a step is drawn with besides itself: its piece of the rail and its
/// dot, the transcript's row it is (for a launch's lines, which only a row
/// of the transcript has), what opens or closes it, whether a command is
/// titled by the description its agent gave it, and how many steps in a
/// row it stands for.
struct StepFace<'a> {
    rail: Rail,
    dot: Dot,
    row: Option<&'a Row>,
    toggle: Rc<dyn Fn(bool)>,
    described: bool,
    repeats: usize,
}

impl ChatPane {
    /// `row`'s widgets.
    pub(super) fn build_row(&self, row: &Row) -> RowView {
        let mut answer_view = None;
        let mut launch_line = None;
        let (inner, railed): (gtk::Widget, Option<Railed>) = match &row.kind {
            Kind::User(user) if user.within_turn => (
                self.on_rail_line(&self.user_widget(row.id, user), user.through),
                None,
            ),
            Kind::User(user) => (self.user_widget(row.id, user).upcast(), None),
            Kind::Answer(answer) => {
                let (railed, view) = self.answer_widget(row, answer);
                answer_view = Some(view);
                (railed.row.clone().upcast(), Some(railed))
            }
            Kind::Thought(thought) => self.railed(self.thought_widget(row, thought)),
            Kind::Step(step) => {
                let (railed, line) = self.step_widget(row, step);
                launch_line = line;
                self.railed(railed)
            }
            Kind::Task(task) => self.railed(self.task_widget(row, task)),
            Kind::Plan(plan) => self.railed(self.plan_widget(row, plan)),
            Kind::Note(text) => self.railed(self.note_widget(row, text)),
            Kind::Answered(answered) => {
                let answers = answered_widget(answered);
                answers.set_margin_top(2);
                self.railed(self.on_rail(&answers, row.rail.unwrap_or_default(), row.dot))
            }
            Kind::Kept(card) => self.railed(self.kept_widget(row, card)),
            Kind::Away(text) => self.railed(self.away_widget(row, text)),
            Kind::Marker { prompt, through } => (self.marker_widget(prompt, *through), None),
        };
        // The row's own box, which wears the blue while its document is
        // the tab in front, and a search hit's light.
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.add_css_class("transcript-row");
        if row.lit {
            outer.add_css_class("doc-open");
        }
        outer.append(&inner);
        RowView {
            widget: outer.upcast(),
            shown: row.clone(),
            lines: railed.map(|railed| railed.rail),
            answer: answer_view,
            launch: launch_line,
        }
    }

    fn railed(&self, railed: Railed) -> (gtk::Widget, Option<Railed>) {
        (railed.row.clone().upcast(), Some(railed))
    }

    /// Bring `view` up to `row` in place, when what changed is its line,
    /// its light, or a streaming answer's text — the changes a row sees
    /// most, and none of which moves anything but itself: whether it could.
    pub(super) fn patch_row(&self, view: &mut RowView, row: &Row) -> bool {
        let same = view.shown.dot == row.dot
            && match (&view.shown.kind, &row.kind, &view.answer) {
                // Whatever changed of an answer — its text, its end, its
                // being shown whole — is drawn into the same widgets: an
                // answer that ended used to be built again, which moved it.
                (Kind::Answer(was), Kind::Answer(is), Some(answer)) => {
                    if was != is {
                        self.fill_answer(answer, row.id, is);
                    }
                    true
                }
                // A subagent's launch whose progress is all that moved:
                // its line says the new count and step in place.
                (Kind::Step(was), Kind::Step(is), _) if was != is => {
                    match (&was.launch, &is.launch, &view.launch) {
                        (Some(had), Some(has), Some(line))
                            if had.same_but_progress(has) && {
                                let mut was = (**was).clone();
                                was.launch = is.launch.clone();
                                was == **is
                            } =>
                        {
                            line.say(has.caption());
                            true
                        }
                        _ => false,
                    }
                }
                (was, is, _) => was == is,
            };
        if !same {
            return false;
        }
        if view.shown.rail != row.rail {
            match (&view.lines, row.rail) {
                (Some(lines), Some(rail))
                    if view.shown.rail.map(|r| r.after_prompt) == Some(rail.after_prompt) =>
                {
                    lines.set_lines(rail.top, rail.bottom);
                }
                _ => return false,
            }
        }
        if view.shown.lit != row.lit {
            if row.lit {
                view.widget.add_css_class("doc-open");
            } else {
                view.widget.remove_css_class("doc-open");
            }
        }
        view.shown = row.clone();
        true
    }

    /// `content` beside its piece of the rail — the connected bullets the
    /// agent's turn is read by (David, 2026-09-07). The line runs up from
    /// the dot when `rail.top`, down from it when `rail.bottom`. Hands back
    /// the row, and its rail for a step to paint (`rail.rs`).
    fn on_rail(&self, content: &impl IsA<gtk::Widget>, rail: Rail, dot_kind: Dot) -> Railed {
        // Under a prompt the step carries the gap itself, so the line can
        // cross it: the content moves down by the gap, and the line runs
        // up across it to the box.
        let gap = if rail.after_prompt {
            PROMPT_GAP
        } else {
            STEP_GAP
        };
        let drawn = super::rail::Rail::new(content, gap);
        drawn.set_lines(rail.top, rail.bottom);
        drawn.set_mark(match dot_kind {
            Dot::Plain => super::rail::Mark::Plain,
            Dot::Note => super::rail::Mark::Hollow,
            Dot::Tone(tone) => super::rail::Mark::Tone(tone),
        });
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, RAIL_GAP);
        row_box.set_margin_start(ROW_OWN_SIDE);
        row_box.set_margin_end(ROW_OWN_SIDE);
        row_box.append(&drawn);
        content.set_hexpand(true);
        content.set_margin_top(gap);
        content.add_css_class("step-content");
        row_box.append(content);
        Railed {
            row: row_box,
            rail: drawn,
        }
    }

    /// A message the user sent, as its card: full width above the turn it
    /// began (David, 2026-09-07: "My prompts show up as full-width in
    /// boxes").
    fn user_widget(&self, id: RowId, user: &User) -> gtk::Box {
        let card = self.prompt_card(&user.text, &user.attachments, id);
        // Where it has got to, under the words: why it has not gone yet,
        // how long it waited, or that it never went.
        let (label, tooltip): (String, Option<String>) = match &user.delivery {
            Delivery::Delivered | Delivery::Sent | Delivery::WithinTurn => return card,
            Delivery::Queued => ("queued — sends when the current turn ends".into(), None),
            Delivery::Asking { told: false } => (
                "queued — asking the agent to end its turn after its current step".into(),
                None,
            ),
            Delivery::Asking { told: true } => (
                "queued — the agent has been asked to end its turn".into(),
                None,
            ),
            Delivery::Held(label) => (label.clone(), None),
            Delivery::Waited(note) => (taste_core::queued::badge(note), Some(note.clone())),
            Delivery::Refused(why) => (
                format!("refused — {}", single_line(why, 200)),
                Some(why.clone()),
            ),
            Delivery::NotSent(why) => (
                format!("not sent — {}", single_line(why, 200)),
                Some(why.clone()),
            ),
            Delivery::Lost => (
                "not delivered — the agent stopped before it took this".into(),
                None,
            ),
            Delivery::Undelivered => (
                "not delivered — the IDE closed before the agent took this".into(),
                None,
            ),
        };
        let badge = gtk::Label::builder()
            .label(&label)
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .css_classes(["dim-label", "caption"])
            .margin_top(CARD_INSET)
            .margin_bottom(CARD_INSET)
            .margin_start(CARD_INSET)
            .margin_end(CARD_INSET)
            .build();
        badge.set_tooltip_text(tooltip.as_deref());
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.append(&badge);
        if matches!(user.delivery, Delivery::Refused(_)) {
            card.add_css_class("refused");
            badge.remove_css_class("dim-label");
            badge.add_css_class("error");
        }
        // A queued message's two controls at the badge's end. Fast-forward:
        // a click asks the agent, at its next use of the IDE's tools, to
        // finish its step and end the turn (`taste_core::nudge`), which
        // sends the message without stopping anything; held two seconds,
        // it stops the turn now, drops the other queued messages, and
        // sends this one next. Stop: the message is dropped before the
        // agent takes it (David, 2026-10-24).
        // Held for an agent that is not up — no turn to finish — the same
        // two: fast-forward puts it first, so it goes on its own when the
        // agent is back, and held drops the others held with it.
        if let (Delivery::Queued | Delivery::Asking { .. } | Delivery::Held(_), Some(prompt)) =
            (&user.delivery, &user.prompt)
        {
            let tooltip = if matches!(user.delivery, Delivery::Held(_)) {
                "Send this first, on its own, when the agent is back. Hold for two seconds to \
                 send only this, dropping the other held messages"
            } else {
                "Ask the agent to finish the step it is on and take this next. Hold for two \
                 seconds to stop it now and send only this, dropping the other queued messages"
            };
            let forward =
                crate::holdbutton::HoldButton::new("media-seek-forward-symbolic", tooltip);
            forward.widget.add_css_class("flat");
            forward.widget.set_valign(gtk::Align::Center);
            {
                let weak = self.weak_self.borrow().clone();
                let prompt = prompt.clone();
                forward.set_on_click(move || {
                    if let Some(pane) = weak.upgrade() {
                        pane.ask_for_turn(&prompt);
                    }
                });
            }
            {
                let weak = self.weak_self.borrow().clone();
                let prompt = prompt.clone();
                forward.set_on_confirm(move || {
                    if let Some(pane) = weak.upgrade() {
                        pane.expedite_prompt(&prompt);
                    }
                });
            }
            // A trash can, not a stop: nothing is running to stop, and
            // what it does is throw the message away.
            let delete = gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .margin_end(CARD_INSET)
                .tooltip_text("Delete this message: it is not sent")
                .build();
            {
                let weak = self.weak_self.borrow().clone();
                let prompt = prompt.clone();
                delete.connect_clicked(move |button| {
                    button.set_sensitive(false);
                    if let Some(pane) = weak.upgrade() {
                        pane.withdraw_prompt(&prompt);
                    }
                });
            }
            line.append(&forward.widget);
            line.append(&delete);
            // Held by the pane: a hold button keeps itself only weakly.
            self.keep_card_hold(prompt, forward);
        }
        card.append(&line);
        card
    }

    /// `content` in the timeline's column, with the line running past it
    /// beside the content when `line`: a prompt waiting inside a turn,
    /// which goes on below it (`User::within_turn`). Without the line, the
    /// column stays, so the card does not move when a step comes below it
    /// and the line is drawn (`User::through`).
    fn on_rail_line(&self, content: &impl IsA<gtk::Widget>, line: bool) -> gtk::Widget {
        let rail = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .width_request(RAIL_WIDTH)
            .hexpand(false)
            .build();
        if line {
            rail.append(
                &gtk::Box::builder()
                    .css_classes(["rail-line"])
                    // On the rail's own pixel column, `(RAIL_WIDTH - 1) / 2`,
                    // where the step rail draws its line (rail.rs): centred,
                    // a 1px line in the 16px column fell between two pixels
                    // and smeared across both, half a pixel off the steps'.
                    .halign(gtk::Align::Start)
                    .margin_start((RAIL_WIDTH - 1) / 2)
                    .vexpand(true)
                    .build(),
            );
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, RAIL_GAP);
        row.set_margin_start(ROW_OWN_SIDE);
        row.append(&rail);
        // The row carries the inset, as a step's does, so the card's edge
        // is the steps' text's.
        content.set_margin_start(0);
        content.set_hexpand(true);
        row.append(content);
        row.upcast()
    }

    /// Where a prompt was typed, which the agent took further down: a
    /// marker that jumps to it. Between two steps the line runs on through
    /// it, beside the rail as a step's content stands.
    fn marker_widget(&self, prompt: &str, through: bool) -> gtk::Widget {
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.append(&gtk::Image::from_icon_name("go-down-symbolic"));
        content.append(
            &gtk::Label::builder()
                .label("sent here — jump to where it was taken")
                .css_classes(["dim-label", "caption"])
                .build(),
        );
        let marker = gtk::Button::builder()
            .child(&content)
            .css_classes(["flat"])
            .tooltip_text("Jump to this prompt, further down")
            .halign(gtk::Align::Center)
            .hexpand(true)
            .margin_top(4)
            .margin_bottom(4)
            .build();
        {
            let weak = self.weak_self.borrow().clone();
            let prompt = prompt.to_string();
            marker.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.scroll_to_prompt(&prompt);
                }
            });
        }
        // Vertical, so the line is given the column's width to be centred
        // in, as a step's is; never expanding, or the column takes the
        // row's spare width and the line leaves the rail.
        let rail = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .width_request(RAIL_WIDTH)
            .hexpand(false)
            .build();
        rail.append(
            &gtk::Box::builder()
                .css_classes(["rail-line"])
                // On the rail's own pixel column, `(RAIL_WIDTH - 1) / 2`,
                // where the step rail draws its line (rail.rs): centred,
                // a 1px line in the 16px column fell between two pixels
                // and smeared across both, half a pixel off the steps'.
                .halign(gtk::Align::Start)
                .margin_start((RAIL_WIDTH - 1) / 2)
                .vexpand(true)
                .visible(through)
                .build(),
        );
        let row = gtk::Box::new(gtk::Orientation::Horizontal, RAIL_GAP);
        row.set_margin_start(ROW_OWN_SIDE);
        row.set_margin_end(ROW_OWN_SIDE);
        row.append(&rail);
        row.append(&marker);
        row.upcast()
    }

    /// The card a prompt is drawn as: the words, clipped long and opened
    /// whole in the editor on a click, a copy button, and the attachments.
    pub(super) fn prompt_card(
        &self,
        text: &str,
        attachments: &[(String, ContentBlock)],
        row: RowId,
    ) -> gtk::Box {
        // No spacing: every row carries the inset itself.
        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.add_css_class("card");
        card.set_margin_top(PROMPT_TOP);
        // No margin below: the first step under the box carries the gap
        // (`PROMPT_GAP`) so the rail's line can run from the box to its dot.
        card.set_margin_bottom(0);
        card.set_margin_start(ROW_OWN_SIDE);
        card.set_margin_end(ROW_OWN_SIDE);
        // Long prompts are clipped in the TEXT, not by the label's line
        // limit, which caps lines per paragraph; the box is the way to the
        // rest (David, 2026-09-07).
        let (head, hidden) = clip_prompt(text);
        if !text.is_empty() {
            // The words, a label a block: what the user quoted with `>`
            // dim beside a bar for each level, as the preview draws a
            // quote (`doc_text`'s `Decor::Quote`), and the rest as typed.
            let body = gtk::Box::new(gtk::Orientation::Vertical, PROMPT_BLOCK_GAP);
            body.set_hexpand(true);
            body.set_margin_top(CARD_INSET);
            body.set_margin_bottom(if hidden > 0 { 2 } else { CARD_INSET });
            body.set_margin_start(CARD_INSET);
            body.set_margin_end(CARD_INSET);
            for block in prompt_blocks(&head) {
                let words = gtk::Label::builder()
                    .label(block.text.as_str())
                    .attributes(&no_hyphens())
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .max_width_chars(40)
                    .xalign(0.0)
                    .hexpand(true)
                    .selectable(hidden == 0)
                    .focusable(false)
                    .build();
                if block.depth == 0 {
                    body.append(&words);
                    continue;
                }
                words.add_css_class("dim-label");
                let quote = gtk::Box::new(gtk::Orientation::Horizontal, QUOTE_BAR_GAP);
                for _ in 0..block.depth {
                    let bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
                    bar.add_css_class("quote-bar");
                    quote.append(&bar);
                }
                quote.append(&words);
                body.append(&quote);
            }
            // At the card's right edge, centred on the first line of text
            // (David, 2026-09-16).
            let copy = gtk::Button::builder()
                .icon_name("edit-copy-symbolic")
                .tooltip_text(if hidden > 0 {
                    "Copy the whole prompt, with the lines not shown"
                } else {
                    "Copy prompt"
                })
                .css_classes(["flat", "circular"])
                .halign(gtk::Align::End)
                .valign(gtk::Align::Start)
                .margin_top(4)
                .margin_end(4)
                .build();
            crate::copy::button(&copy, Ok(text.to_string()));
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            line.set_hexpand(true);
            body.set_halign(gtk::Align::Fill);
            line.append(&body);
            line.append(&copy);
            card.append(&line);
            if hidden > 0 {
                let more = gtk::Label::builder()
                    .label(format!(
                        "… {hidden} more line{} · click to open in the editor",
                        if hidden == 1 { "" } else { "s" }
                    ))
                    .xalign(0.0)
                    .css_classes(["caption", "dim-label"])
                    .margin_start(CARD_INSET)
                    .margin_end(CARD_INSET)
                    .margin_bottom(CARD_INSET - 2)
                    .build();
                card.append(&more);
                let key = self.row_doc(row, "prompt");
                let open = self.opener(
                    &key,
                    Document::Text {
                        title: stamp_now(),
                        body: text.to_string(),
                        markdown: false,
                        role: crate::chatdoc::TextRole::Prompt,
                    },
                );
                let click = gtk::GestureClick::new();
                click.connect_released(move |_, _, _, _| open());
                card.add_controller(click);
                card.set_cursor_from_name(Some("pointer"));
                card.set_tooltip_text(Some("Open the whole prompt in the editor"));
                card.add_css_class("clipped-prompt");
            }
        }
        // Images get an openable thumbnail; everything else stays a name on
        // the paperclip row. The thumbnail stands empty, at its size, until
        // glycin has decoded the picture; one that cannot be decoded says
        // so in its place.
        let mut thumbnails: Vec<(String, &ImageContent)> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for (label, block) in attachments {
            match block {
                ContentBlock::Image(image) => thumbnails.push((label.clone(), image)),
                _ => names.push(label.clone()),
            }
        }
        if !thumbnails.is_empty() {
            let strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            strip.set_margin_top(CARD_INSET);
            strip.set_margin_bottom(CARD_INSET);
            strip.set_margin_start(CARD_INSET);
            strip.set_margin_end(CARD_INSET);
            for (label, image) in thumbnails {
                let picture = image_thumbnail();
                let button = gtk::Button::builder()
                    .child(&picture)
                    .tooltip_text(format!("Open {label}"))
                    .css_classes(["flat"])
                    .build();
                let decoded: Rc<RefCell<Option<gtk::gdk::Texture>>> = Rc::default();
                let opened = decoded.clone();
                let title = label.clone();
                button.connect_clicked(move |button| {
                    if let Some(texture) = opened.borrow().as_ref() {
                        present_image_dialog(button, &title, texture);
                    }
                });
                let weak = button.downgrade();
                decode_image_later(image, move |result| {
                    let Some(button) = weak.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(texture) => {
                            picture.set_paintable(Some(&texture));
                            *decoded.borrow_mut() = Some(texture);
                        }
                        Err(why) => {
                            let missing = gtk::Image::from_icon_name("image-missing-symbolic");
                            missing.set_pixel_size(crate::composer::ATTACHMENT_THUMBNAIL_PX / 2);
                            missing.set_size_request(
                                crate::composer::ATTACHMENT_THUMBNAIL_PX,
                                crate::composer::ATTACHMENT_THUMBNAIL_PX,
                            );
                            button.set_child(Some(&missing));
                            button.set_tooltip_text(Some(&format!(
                                "{label} could not be decoded: {why}"
                            )));
                        }
                    }
                });
                strip.append(&button);
            }
            card.append(&strip);
        }
        if !names.is_empty() {
            let attached = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            attached.set_margin_top(CARD_INSET);
            attached.set_margin_bottom(CARD_INSET);
            attached.set_margin_start(CARD_INSET);
            attached.set_margin_end(CARD_INSET);
            let clip = gtk::Image::from_icon_name("mail-attachment-symbolic");
            clip.add_css_class("dim-label");
            attached.append(&clip);
            let label = gtk::Label::builder()
                .label(names.join(", "))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .css_classes(["dim-label", "caption"])
                .build()
                .full_text_on_hover();
            attached.append(&label);
            card.append(&attached);
        }
        card
    }

    /// An answer: its Markdown, drawn as it streams and as it ends alike —
    /// clipped long, the whole of it one click away, and whole when the
    /// turn's suggested replies choose from it.
    fn answer_widget(&self, row: &Row, answer: &Answer) -> (Railed, Rc<AnswerView>) {
        let rail = row.rail.unwrap_or_default();
        let events = self.workspace.events.clone();
        let on_link: Rc<dyn Fn(&str)> = Rc::new(move |url: &str| {
            events.publish(taste_core::Event::OpenUrlRequested(url.to_string()))
        });
        let doc = crate::markdown_view::Incremental::new(on_link, self.document_base());
        // As a response's prose is set: flush to the column, its blocks a
        // little closer than a document's.
        doc.root.set_margin_top(0);
        doc.root.set_margin_bottom(0);
        doc.root.set_margin_start(0);
        doc.root.set_margin_end(0);
        doc.root.set_spacing(6);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
        body.set_hexpand(true);
        if answer.begun_before {
            // Above the words, which begin mid-answer: what they run on
            // from is gone, and saying so is the only honest drawing.
            body.append(
                &gtk::Label::builder()
                    .label(CUT_ANSWER)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .css_classes(["dim-label", "caption"])
                    .margin_bottom(4)
                    .build(),
            );
        }
        body.append(&doc.root);
        let more = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&more);
        let view = Rc::new(AnswerView {
            body: body.clone(),
            doc,
            more,
            more_for: Cell::new(None),
            pending: RefCell::new(None),
            queued: Cell::new(false),
            drawn: Cell::new(false),
            text: RefCell::new(String::new()),
        });
        self.fill_answer(&view, row.id, answer);
        (self.on_rail(&body, rail, row.dot), view)
    }

    /// Draw `answer` into its view: the head of a long one — the same head
    /// as it streams as once it has ended, `clip_prose` deciding it from
    /// the first lines alone — and the line that opens the rest. Streaming,
    /// the text is drawn at the next frame, once however many updates
    /// arrived; ended, at once.
    fn fill_answer(&self, view: &Rc<AnswerView>, id: super::model::RowId, answer: &Answer) {
        // An answer whose start went may begin inside a code block: its
        // fence given back, so what follows is not read inside out, and
        // that block said to be cut rather than copied as though whole.
        let mended = answer
            .begun_before
            .then(|| reopened_fence(&answer.text))
            .flatten();
        view.doc.starts_inside_code(mended.is_some());
        let text = mended.as_deref().unwrap_or(&answer.text);
        let (head, hidden) = if answer.whole {
            (text.to_string(), 0)
        } else {
            crate::chatdoc::clip_prose(text, PROSE_CLIP_LINES, PROSE_CLIP_CHARS)
        };
        // The whole as well when the head is less: its code blocks copy
        // the blocks whole (`Incremental::set_clipped`).
        let whole = (hidden > 0).then(|| text.to_string());
        if *view.text.borrow() != text {
            *view.text.borrow_mut() = text.to_string();
        }
        if answer.done || !view.drawn.replace(true) {
            view.pending.borrow_mut().take();
            draw_answer(&view.doc, &head, whole.as_deref());
        } else {
            *view.pending.borrow_mut() = Some((head, whole));
            if !view.queued.replace(true) {
                let weak = Rc::downgrade(view);
                view.body.add_tick_callback(move |_, _| {
                    if let Some(view) = weak.upgrade() {
                        view.queued.set(false);
                        if let Some((head, whole)) = view.pending.borrow_mut().take() {
                            draw_answer(&view.doc, &head, whole.as_deref());
                        }
                    }
                    glib::ControlFlow::Break
                });
            }
        }
        // The more line, said anew when what it hides changes, and once
        // more when the answer ends, so the document it opens is the whole.
        let wanted = (hidden > 0).then_some((hidden, answer.done));
        if view.more_for.replace(wanted) != wanted {
            while let Some(child) = view.more.first_child() {
                view.more.remove(&child);
            }
            if hidden > 0 {
                let key = self.row_doc(id, "response");
                let weak = Rc::downgrade(view);
                view.more.append(&self.more_button_with(
                    &key,
                    hidden,
                    "Open the whole response in the editor",
                    Rc::new(move || {
                        Document::Text {
                            title: stamp_now(),
                            body: weak
                                .upgrade()
                                .map(|view| view.text.borrow().clone())
                                .unwrap_or_default(),
                            markdown: true,
                            role: crate::chatdoc::TextRole::Response,
                        }
                    }),
                ));
            }
        }
    }

    /// Where a response's paths point, and where its images are: the
    /// environment's checkout.
    pub(super) fn document_base(&self) -> Option<crate::markdown_view::DocumentBase> {
        self.environments.get(&self.environment).map(|supervisor| {
            let root = supervisor.checkout().path().to_path_buf();
            let events = self.workspace.events.clone();
            crate::markdown_view::DocumentBase {
                files: supervisor.files(),
                dir: root.clone(),
                root,
                open_file: Rc::new(move |path, at| {
                    events.publish(taste_core::Event::OpenFileRequested { path, at });
                }),
            }
        })
    }

    /// A thought: an aside, folded under a dim header that says how long it
    /// took and what it opened with.
    fn thought_widget(&self, row: &Row, thought: &Thought) -> Railed {
        let view = thought_body(&thought.text);
        let header = gtk::Label::builder()
            .label(thought.header.as_deref().unwrap_or("Thinking…"))
            .css_classes(["dim-label", "caption"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(40)
            .xalign(0.0)
            .build()
            .full_text_on_hover();
        let expander = gtk::Expander::builder()
            .label_widget(&header)
            .child(&view)
            .build();
        self.on_rail(&expander, row.rail.unwrap_or_default(), row.dot)
    }

    /// A background task's end, as a step: what it was, how it ended on its
    /// dot, and its report one click away.
    fn task_widget(&self, row: &Row, task: &Task) -> Railed {
        let label = gtk::Label::builder()
            .label(&task.title)
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .attributes(&no_hyphens())
            .css_classes(["tool-title"])
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
        body.append(&label);
        if let Some(report) = &task.report {
            let key = self.row_doc(row.id, "task");
            let lines = report.lines().count();
            body.append(&self.open_line(
                &key,
                &format!(
                    "report · {lines} line{} · open in the editor",
                    if lines == 1 { "" } else { "s" }
                ),
                "Open the task's report in the editor",
                Document::Text {
                    title: stamp_now(),
                    body: report.clone(),
                    markdown: true,
                    role: crate::chatdoc::TextRole::Response,
                },
            ));
        }
        self.on_rail(&body, row.rail.unwrap_or_default(), row.dot)
    }

    /// The turn's plan, as a checklist on the rail.
    fn plan_widget(&self, row: &Row, plan: &PlanCard) -> Railed {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
        card.set_widget_name("plan-card");
        for (entry, status) in &plan.entries {
            let icon = gtk::Image::from_icon_name(match status {
                PlanEntryStatus::Completed => "object-select-symbolic",
                PlanEntryStatus::InProgress => "content-loading-symbolic",
                _ => "radio-symbolic",
            });
            icon.set_valign(gtk::Align::Start);
            icon.set_margin_top(3);
            let label = gtk::Label::builder()
                .label(entry)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .max_width_chars(40)
                .xalign(0.0)
                .hexpand(true)
                .build();
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            line.append(&icon);
            line.append(&label);
            card.append(&line);
        }
        self.on_rail(&card, row.rail.unwrap_or_default(), row.dot)
    }

    /// The note for a stretch no IDE was attached: dim, as a note is, but
    /// whole rather than folded to a line, since it is the one that says
    /// what happened meanwhile.
    fn away_widget(&self, row: &Row, text: &str) -> Railed {
        let label = gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .attributes(&no_hyphens())
            .max_width_chars(40)
            .css_classes(["dim-label", "caption", "away-note"])
            .margin_top(2)
            .margin_bottom(2)
            .build();
        self.on_rail(&label, row.rail.unwrap_or_default(), row.dot)
    }

    /// A request kept while no IDE was attached: what it asked, when, and
    /// what it was answered then; and, until the user has, the way to
    /// answer it now, which sends the agent a new prompt.
    fn kept_widget(&self, row: &Row, card: &KeptCard) -> Railed {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
        body.add_css_class("kept-card");
        body.append(
            &gtk::Label::builder()
                .label(&card.title)
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .attributes(&no_hyphens())
                .css_classes(["tool-title"])
                .build(),
        );
        body.append(
            &gtk::Label::builder()
                .label(kept_caption(card))
                .xalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .attributes(&no_hyphens())
                .css_classes(["caption", "dim-label"])
                .build(),
        );
        if card.now.is_none() {
            let button = gtk::Button::builder()
                .label(if card.is_question() {
                    "Answer…"
                } else {
                    "Allow Now"
                })
                .tooltip_text(if card.is_question() {
                    "Answer these questions now: your answer goes to the agent as a new message"
                } else {
                    "Tell the agent it may go ahead now, as a new message"
                })
                .halign(gtk::Align::Start)
                .margin_top(4)
                .margin_bottom(2)
                .css_classes(["pill-action", "kept-answer"])
                .build();
            let weak = self.weak_self.borrow().clone();
            let n = card.n;
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.answer_kept(n);
                }
            });
            body.append(&button);
        }
        self.on_rail(&body, row.rail.unwrap_or_default(), row.dot)
    }

    /// A note: one dim line, an aside between two steps — and a note too
    /// long for its line opens to the whole of it, since an ellipsis in
    /// the middle of a reason is half an error. The whole line is the
    /// click, as a step's header is: the chevron at its end only says it
    /// opens. A button of its own there stood at the transcript's edge
    /// under the scrollbar, and a click meant for one hit the other
    /// (David, 2026-11-19).
    fn note_widget(&self, row: &Row, text: &str) -> Railed {
        let label = gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(40)
            .lines(1)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .margin_top(2)
            .margin_bottom(2)
            .build()
            .full_text_on_hover();
        let content: gtk::Widget = if text.lines().count() <= 1 && text.chars().count() <= 80 {
            label.upcast()
        } else {
            let chevron = gtk::Image::from_icon_name("pan-end-symbolic");
            chevron.set_valign(gtk::Align::Start);
            chevron.set_margin_top(2);
            chevron.add_css_class("dim-label");
            let line = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(4)
                .build();
            line.append(&label);
            line.append(&chevron);
            let toggle = gtk::Button::builder()
                .child(&line)
                .css_classes(["flat", "step-toggle"])
                .hexpand(true)
                .tooltip_text("Read the whole note")
                .build();
            let open = std::cell::Cell::new(false);
            toggle.connect_clicked(move |button| {
                let now = !open.get();
                open.set(now);
                label.set_ellipsize(if now {
                    gtk::pango::EllipsizeMode::None
                } else {
                    gtk::pango::EllipsizeMode::End
                });
                label.set_lines(if now { -1 } else { 1 });
                chevron.set_icon_name(Some(if now {
                    "pan-down-symbolic"
                } else {
                    "pan-end-symbolic"
                }));
                button.set_tooltip_text(Some(if now {
                    "Fold this note back to one line"
                } else {
                    "Read the whole note"
                }));
            });
            toggle.upcast()
        };
        self.on_rail(&content, row.rail.unwrap_or_default(), row.dot)
    }

    /// A step's title, as shown: an act's headline, or the call worded in
    /// English, or the adapter's own words (`step_title`).
    pub(super) fn step_shown_title(step: &Step) -> String {
        match step.act {
            Some(kind) => act_headline(kind, step.input.as_ref(), step.act_output.as_ref()),
            None => step_title(step.key(), step.input.as_ref(), step.output.as_ref())
                .unwrap_or_else(|| single_line(&step.title, 200)),
        }
    }

    /// One tool call on the timeline, Claude Code's shape: the dot says how
    /// it went, the title what it was, a dim line under it what came of it;
    /// opened, what it did.
    fn step_widget(&self, row: &Row, step: &Step) -> (Railed, Option<Rc<LaunchLine>>) {
        let weak = self.weak_self.borrow().clone();
        let id = row.id;
        let toggle: Rc<dyn Fn(bool)> = Rc::new(move |open| {
            if let Some(pane) = weak.upgrade() {
                pane.set_step_expanded(id, open);
            }
        });
        self.step_face(
            step,
            StepFace {
                rail: row.rail.unwrap_or_default(),
                dot: row.dot,
                row: Some(row),
                toggle,
                described: false,
                repeats: 1,
            },
        )
    }

    /// One of a subagent's own steps on its page in the Subagents tab, as
    /// the transcript draws a step — its light on a rail, its title, the
    /// dim line of what came of it, and a click that opens it in place —
    /// since its steps are rows of no transcript. `repeats` is how many
    /// steps in a row it stands for, the same step taken again and again
    /// (a wait polled, a log read), drawn once and counted; it opens onto
    /// the last of them. Hands back the row and its rail, whose lines the
    /// page sets as steps are added below it.
    pub(super) fn subagent_step(
        &self,
        step: &Step,
        repeats: usize,
        rail: Rail,
    ) -> (gtk::Widget, super::rail::Rail) {
        let weak = self.weak_self.borrow().clone();
        let call = step.call.clone();
        let toggle: Rc<dyn Fn(bool)> = Rc::new(move |open| {
            if let Some(pane) = weak.upgrade() {
                pane.update_model(|model| model.set_child_expanded(&call, open));
            }
        });
        let (railed, _) = self.step_face(
            step,
            StepFace {
                rail,
                dot: Dot::Plain,
                row: None,
                toggle,
                described: true,
                repeats,
            },
        );
        // The page's column is inset already.
        railed.row.set_margin_start(0);
        railed.row.set_margin_end(0);
        (railed.row.upcast(), railed.rail)
    }

    fn step_face(&self, step: &Step, face: StepFace) -> (Railed, Option<Rc<LaunchLine>>) {
        // On a subagent's page, a command by what its agent said it does,
        // or by itself less the `cd` into its checkout (`Step::gist`).
        let described = face.described.then(|| step.description()).flatten();
        let mut shown = if face.described {
            step.gist()
        } else {
            Self::step_shown_title(step)
        };
        if face.repeats > 1 {
            shown = format!("{shown} \u{00d7}{}", face.repeats);
        }
        let title_label = gtk::Label::builder()
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["tool-title"])
            .label(shown.as_str())
            .build()
            .full_text_on_hover();
        // The whole sentence on hover; the raw name never (David,
        // 2026-10-09).
        title_label.set_tooltip_text(Some(&match step.act {
            Some(_) => shown.clone(),
            None => step_title(step.key(), step.input.as_ref(), step.output.as_ref())
                .unwrap_or_else(|| step.title.clone()),
        }));
        // Only what shows is built: a row is styled, measured, and laid
        // out for every widget in it, hidden or not, each time it comes on
        // screen.
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        if let Some(kind) = step.act {
            title_label.add_css_class("act-title");
            let (icon, tone) = act_icon(kind, step.input.as_ref(), step.act_output.as_ref());
            let act_glyph = gtk::Image::from_icon_name(icon);
            act_glyph.set_valign(gtk::Align::Center);
            act_glyph.add_css_class("act-icon");
            if let Some(tone) = tone {
                act_glyph.add_css_class(tone);
            }
            header.append(&act_glyph);
        }
        // A command's step in the face its IN/OUT block is in.
        let command = is_command_call(step.kind, step.key());
        // A command titled by what its agent said it does is in words, the
        // command itself on hover and in its IN once open.
        let command_title = command
            && described.is_none()
            && match mcp_tool_name(step.key()).as_deref() {
                Some("ide_exec") => command_input_line("ide_exec", step.input.as_ref()).is_some(),
                Some(_) => false,
                None => true,
            };
        if command_title {
            title_label.add_css_class("monospace");
        }
        header.append(&title_label);
        // Right-hand end of the header: who said yes, not how it went.
        if let Some((icon, tooltip)) = &step.permission {
            let permission = gtk::Image::from_icon_name(icon);
            permission.set_valign(gtk::Align::Center);
            permission.add_css_class("dim-label");
            permission.set_tooltip_text(Some(tooltip));
            header.append(&permission);
        }
        // A subagent's launch in the transcript opens the subagent's page,
        // as that page's own link comes back here: what opening it in
        // place showed was the launch's result, the harness's words about
        // the launch, and not the subagent (David, 2026-12-20: "this
        // should primarily link to the subagent's full view").
        let opens_subagent = step.launch.is_some() && face.row.is_some();
        let has_content = step_has_content(step) && !opens_subagent;
        // What a Stop would stop: the agent's own terminal for this call,
        // found by its id — running on in the background after the call has
        // finished, when the agent says it can stop it — or, while the call
        // runs, a shell of the IDE's by its command.
        let shell = (step.kind == ToolKind::Execute)
            .then(|| {
                step.stoppable
                    .then(|| call_shell(&self.workspace.shells, &self.environment, &step.call))
                    .flatten()
                    .or_else(|| {
                        step.running
                            .then(|| {
                                running_shell(
                                    &self.workspace.shells,
                                    &self.environment,
                                    &step.title,
                                )
                            })
                            .flatten()
                    })
            })
            .flatten()
            .filter(|entry| entry.killable);
        let killable = shell.is_some();
        // The disclosure, at the END of the line, only once there is
        // something to open onto; it shares its slot with the Kill.
        if opens_subagent {
            let arrow = gtk::Image::from_icon_name("go-next-symbolic");
            arrow.set_valign(gtk::Align::Center);
            arrow.add_css_class("dim-label");
            header.append(&arrow);
        } else if has_content && !killable {
            let arrow = gtk::Image::from_icon_name(if step.expanded {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            });
            arrow.set_valign(gtk::Align::Center);
            arrow.add_css_class("dim-label");
            header.append(&arrow);
        }
        let head = gtk::Box::new(gtk::Orientation::Vertical, 0);
        head.append(&header);
        // An answered question's options say more than "2 fields": they
        // stand in for the summary, under the header.
        // A subagent's launch says the subagent instead, on a line of its
        // own below.
        if let Some(text) = self
            .step_summary(step)
            .filter(|_| !step.expanded && step.answered.is_none() && step.launch.is_none())
        {
            let summary = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["caption", "dim-label", "step-summary"])
                .label(text)
                .build()
                .full_text_on_hover();
            if command {
                summary.add_css_class("monospace");
            }
            head.append(&summary);
        }
        let toggle = gtk::Button::builder()
            .child(&head)
            .css_classes(["flat", "step-toggle"])
            .can_target(has_content || opens_subagent)
            .can_focus(has_content || opens_subagent)
            .hexpand(true)
            .build();
        if opens_subagent {
            toggle.set_tooltip_text(Some(
                "Show this subagent and its steps in the Subagents tab",
            ));
            let weak = self.weak_self.borrow().clone();
            let call = step.call.clone();
            toggle.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.show_subagent(&call);
                }
            });
        } else {
            let open = !step.expanded;
            let flip = face.toggle.clone();
            toggle.connect_clicked(move |_| flip(open));
        }
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        if killable {
            let kill = gtk::Button::builder()
                .icon_name("media-playback-stop-symbolic")
                .css_classes(["flat", "circular", "step-kill"])
                .valign(gtk::Align::Start)
                .tooltip_text("Stop this command. The output stays, and the agent is told it died.")
                .build();
            let shells = self.workspace.shells.clone();
            let id = shell.as_ref().map(|entry| entry.id);
            kill.connect_clicked(move |button| {
                button.set_sensitive(false);
                if let Some(id) = id {
                    shells.kill(id);
                }
            });
            let head_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            head_row.append(&toggle);
            head_row.append(&kill);
            body.append(&head_row);
        } else {
            body.append(&toggle);
        }
        let launch_line = step
            .launch
            .as_ref()
            .zip(face.row)
            .map(|(launch, row)| self.launch_lines(row, step, launch, &body));
        // The question it asked, as answered: shown open or closed, and
        // not part of the toggle, since it is read rather than clicked.
        if let Some(answered) = &step.answered {
            let answers = answered_widget(answered);
            answers.set_margin_top(4);
            answers.set_margin_bottom(2);
            body.append(&answers);
        }
        if step.expanded && has_content {
            let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
            content.set_margin_top(2);
            content.set_margin_bottom(4);
            self.step_content(step, &content);
            body.append(&content);
        }
        let railed = self.on_rail(&body, face.rail, face.dot);
        // The traffic light: green finished, red failed, the question's
        // amber while one is open, the spinner while it runs.
        let rail = &railed.rail;
        // A launch's light is its subagent's: a background one's call
        // completes as it starts, and the subagent runs on.
        let (tone, running) = match &step.launch {
            Some(launch) => (launch.state.tone(), launch.state == State::Running),
            None => (step.tone, step.running),
        };
        rail.set_mark(match (step.waiting, tone) {
            (true, _) => super::rail::Mark::Tone("wait"),
            (false, "cut") => super::rail::Mark::Cut,
            (false, tone) => super::rail::Mark::Tone(tone),
        });
        rail.set_running(running);
        if let Some(launch) = &step.launch {
            match launch.state {
                State::Ended => rail.set_tooltip_text(Some(
                    "Its turn ended without its report reaching the chat, so how it ended is \
                     not known",
                )),
                State::Stopped => rail.set_tooltip_text(Some("Stopped with its turn")),
                _ => {}
            }
        } else if tone == "cut" {
            rail.set_tooltip_text(Some("Never reported finishing: its turn ended first"));
        } else if step.rebuild_took_the_agent {
            rail.set_tooltip_text(Some(
                "The rebuild started, and stopped this agent's container as a rebuild does — \
                 the call's connection went with it. The agent comes back when the rebuild \
                 finishes.",
            ));
        }
        (railed, launch_line)
    }

    /// A subagent's launch's lines, under its title in `body`: the
    /// subagent, how far it has got, and the step it is on — the click
    /// that opens its page in the Subagents tab, where its steps are —
    /// and, once it has handed one back, its report.
    fn launch_lines(
        &self,
        row: &Row,
        step: &Step,
        launch: &super::model::Launch,
        body: &gtk::Box,
    ) -> Rc<LaunchLine> {
        let glyph = gtk::Image::from_icon_name(super::agents_tab::AGENTS_ICON);
        glyph.set_pixel_size(12);
        glyph.set_valign(gtk::Align::Center);
        glyph.add_css_class("dim-label");
        let label = gtk::Label::builder()
            .label(launch.caption())
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["dim-label"])
            .build()
            .full_text_on_hover();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        content.append(&glyph);
        content.append(&label);
        let button = gtk::Button::builder()
            .child(&content)
            .tooltip_text("Show this subagent and its steps in the Subagents tab")
            .css_classes(["flat", "open-more", "subagent-line"])
            // Across the step, as its header is: the line is the click,
            // and its text ellipsizes on the column's edge.
            .halign(gtk::Align::Fill)
            .build();
        {
            let weak = self.weak_self.borrow().clone();
            let call = step.call.clone();
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.show_subagent(&call);
                }
            });
        }
        body.append(&button);
        if let Some(report) = &launch.report {
            let lines = report.lines().count();
            body.append(&self.open_line(
                &self.row_doc(row.id, "subagent-report"),
                &format!(
                    "report · {lines} line{} · open in the editor",
                    if lines == 1 { "" } else { "s" }
                ),
                "Open the subagent's report in the editor",
                Document::Text {
                    title: format!(
                        "{} · report",
                        single_line(&Self::step_shown_title(step), 60)
                    ),
                    body: report.clone(),
                    markdown: true,
                    role: crate::chatdoc::TextRole::Response,
                },
            ));
        }
        Rc::new(LaunchLine {
            label,
            pending: RefCell::new(None),
            queued: Cell::new(false),
        })
    }

    /// What a step opens onto, whole, as one document: a command and all
    /// it printed, an edit, or its result's text. None while it has
    /// nothing to show. A subagent's own steps, which are not rows to open
    /// in place, open this from the Subagents tab.
    pub(super) fn step_document(step: &Step) -> Option<Document> {
        let content = step.content.as_ref()?;
        if is_command_call(step.kind, step.key()) {
            let command = mcp_tool_name(step.key())
                .filter(|name| is_ide_command_tool(name))
                .and_then(|name| command_input_line(&name, step.input.as_ref()))
                .unwrap_or_else(|| step.title.clone());
            let output = step_command_output(step, content);
            return Some(Document::Command { command, output });
        }
        content.iter().find_map(|item| match item {
            ToolCallContent::Diff(diff) => Some(Document::Edit(edit_from(diff))),
            ToolCallContent::Content(block) => {
                result_text(&block.content).map(|text| Document::Text {
                    title: single_line(&Self::step_shown_title(step), 60),
                    body: text,
                    markdown: false,
                    role: crate::chatdoc::TextRole::Result,
                })
            }
            _ => None,
        })
    }

    /// The step's one dim line while it is closed: the last line the
    /// command printed, the size of the edit, the fields or lines of the
    /// result.
    fn step_summary(&self, step: &Step) -> Option<String> {
        let content = step.content.as_ref()?;
        if is_command_call(step.kind, step.key()) {
            return crate::chatdoc::digest(&step_command_output(step, content));
        }
        let mut summary = None;
        for item in content {
            match item {
                ToolCallContent::Diff(diff) => {
                    let (added, removed) = crate::chatdoc::edit_counts(&edit_from(diff));
                    summary = Some(format!("+{added} −{removed}"));
                }
                ToolCallContent::Content(block) => {
                    if let Some(fields) = result_text(&block.content).and_then(|t| json_fields(&t))
                    {
                        summary.get_or_insert_with(|| {
                            fields
                                .iter()
                                .find(|(k, _)| k == "Status" || k == "State")
                                .map(|(_, v)| v.clone())
                                .unwrap_or_else(|| match fields.len() {
                                    1 => "1 field".to_string(),
                                    n => format!("{n} fields"),
                                })
                        });
                    } else if let Some(text) = result_text(&block.content) {
                        summary.get_or_insert_with(|| {
                            let lines = text.lines().count();
                            format!("{lines} line{}", if lines == 1 { "" } else { "s" })
                        });
                    }
                }
                _ => {}
            }
        }
        summary
    }

    /// What a step opens onto, built into `into`: a command's IN/OUT
    /// block, an edit's diff, a result's fields or text — each openable
    /// whole in the editor.
    fn step_content(&self, step: &Step, into: &gtk::Box) {
        let Some(content) = step.content.as_ref() else {
            return;
        };
        if is_command_call(step.kind, step.key()) {
            // Claude Code's IN/OUT: IN is what was asked, OUT everything
            // printed (David, 2026-09-07; i-0016, i-0017).
            let command = mcp_tool_name(step.key())
                .filter(|name| is_ide_command_tool(name))
                .and_then(|name| command_input_line(&name, step.input.as_ref()))
                .unwrap_or_else(|| step.title.clone());
            let output = step_command_output(step, content);
            let key = format!("{}/command", step.call);
            let open = self.opener(
                &key,
                Document::Command {
                    command: command.clone(),
                    output: output.clone(),
                },
            );
            into.append(&crate::chatdoc::command_block(
                &command,
                &output,
                Some(OUTPUT_CLIP_LINES),
                Some(open),
            ));
            return;
        }
        let title = single_line(&Self::step_shown_title(step), 60);
        for (index, item) in content.iter().enumerate() {
            match item {
                ToolCallContent::Diff(diff) => {
                    let edit = edit_from(diff);
                    let view = crate::chatdoc::diff_view(
                        &edit,
                        Some(DIFF_CLIP_LINES),
                        crate::chatdoc::Layout::Auto,
                    );
                    let key = format!("{}/edit-{index}", step.call);
                    let open = self.opener(&key, Document::Edit(edit.clone()));
                    into.append(&crate::chatdoc::diff_header(
                        &edit,
                        view.added,
                        view.removed,
                        Some(open),
                    ));
                    into.append(&view.widget);
                }
                ToolCallContent::Content(block) => {
                    let Some(text) = result_text(&block.content) else {
                        continue;
                    };
                    let key = format!("{}/result-{index}", step.call);
                    if let Some(fields) = json_fields(&text) {
                        into.append(&fields_grid(&fields));
                        into.append(&self.more_button(
                            &key,
                            0,
                            "Open the whole result in the editor",
                            Document::Text {
                                title: title.clone(),
                                body: text,
                                markdown: false,
                                role: crate::chatdoc::TextRole::Result,
                            },
                        ));
                    } else {
                        let (head, hidden) = crate::chatdoc::clip_lines(&text, OUTPUT_CLIP_LINES);
                        into.append(
                            &gtk::Label::builder()
                                .label(head)
                                .attributes(&no_hyphens())
                                .wrap(true)
                                .wrap_mode(gtk::pango::WrapMode::WordChar)
                                .max_width_chars(40)
                                .xalign(0.0)
                                .selectable(true)
                                .focusable(false)
                                .css_classes(["caption"])
                                .build(),
                        );
                        if hidden > 0 {
                            into.append(&self.more_button(
                                &key,
                                hidden,
                                "Open the whole result in the editor",
                                Document::Text {
                                    title: title.clone(),
                                    body: text,
                                    markdown: false,
                                    role: crate::chatdoc::TextRole::Result,
                                },
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// What a kept request's card says under its title: "Permission asked at
/// 14:05, while no IDE was attached — answered “Reject”", and, once the
/// user has answered it, "; you allowed it since".
fn kept_caption(card: &KeptCard) -> String {
    let what = if card.is_question() {
        "Asked"
    } else {
        "Permission asked"
    };
    let mut caption = format!(
        "{what} at {}, while no IDE was attached — {}",
        super::model::local_time(&card.at, false),
        card.answered_then()
    );
    if let Some(now) = &card.now {
        caption.push_str(&format!("; you {now} it since"));
    }
    caption
}

/// A question's answer, as the log keeps it: each question's name and
/// words, if it has them, and its options as the card drew them — the
/// chosen ones with their radio filled or their box ticked, in the body's
/// colour, and the rest empty and dim — then what the user wrote of their
/// own, which was an option too. A skipped form says so under its options,
/// none of them chosen. Read, not used: the indicators are the card's own
/// check buttons, out of reach of the pointer and the keyboard.
fn answered_widget(answered: &Answered) -> gtk::Box {
    let questions = gtk::Box::new(gtk::Orientation::Vertical, 10);
    questions.add_css_class("answered");
    for asked in &answered.questions {
        questions.append(&asked_widget(asked));
    }
    if answered.skipped {
        questions.append(
            &gtk::Label::builder()
                .label("Skipped")
                .xalign(0.0)
                .css_classes(["caption", "dim-label"])
                .build(),
        );
    }
    questions
}

/// One question of [`answered_widget`].
fn asked_widget(asked: &Asked) -> gtk::Box {
    let group = gtk::Box::new(gtk::Orientation::Vertical, 2);
    if let Some(title) = &asked.title {
        group.append(
            &gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .wrap(true)
                .css_classes(["caption-heading"])
                .build(),
        );
    }
    if let Some(question) = &asked.question {
        let words = gtk::Label::builder()
            .label(question)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .attributes(&no_hyphens())
            .margin_bottom(2)
            .build();
        group.append(&words);
    }
    let mut leader: Option<gtk::CheckButton> = None;
    let mut indicator = |chosen: bool| {
        let button = gtk::CheckButton::builder()
            .active(chosen)
            .can_target(false)
            .can_focus(false)
            .build();
        if !asked.several {
            match &leader {
                Some(leader) => button.set_group(Some(leader)),
                None => leader = Some(button.clone()),
            }
            // Joining a group can take the mark from the leader.
            button.set_active(chosen);
        }
        button
    };
    for option in &asked.options {
        group.append(&answered_option(
            &indicator(option.chosen),
            &option.label,
            option.description.as_deref(),
            option.chosen,
        ));
    }
    if let Some(own) = &asked.own {
        // Without options, what was written is the whole answer: no
        // indicator beside it, since there was nothing to choose from.
        if asked.options.is_empty() {
            group.append(
                &gtk::Label::builder()
                    .label(own)
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .attributes(&no_hyphens())
                    .build(),
            );
        } else {
            group.append(&answered_option(
                &indicator(true),
                own,
                Some("Your own answer"),
                true,
            ));
        }
    }
    group
}

/// An option of an answered question: the card's option row
/// (`question_option`), its indicator set and out of reach, and dim unless
/// it was chosen.
fn answered_option(
    button: &gtk::CheckButton,
    title: &str,
    description: Option<&str>,
    chosen: bool,
) -> gtk::Box {
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_margin_top(QUESTION_TITLE_DROP);
    let label = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .attributes(&no_hyphens())
        .build();
    text.append(&label);
    if let Some(description) = description {
        let under = gtk::Label::builder()
            .label(description)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .attributes(&no_hyphens())
            .css_classes(["caption"])
            .build();
        // The row's own dimming covers an option not chosen; a chosen
        // one's description is dim on its own, as the card has it.
        if chosen {
            under.add_css_class("dim-label");
        }
        text.append(&under);
    }
    button.set_valign(gtk::Align::Start);
    button.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("question-option");
    row.add_css_class(if chosen { "chosen" } else { "dim-label" });
    row.append(button);
    row.append(&text);
    row
}

/// A thought's text, as it shows opened: a label, not a text view. A
/// `GtkTextView` reports the height of its last layout, and a thought's has
/// never been laid out when its expander first opens — so it answered at
/// its narrowest, wrapped a few characters a line, and the row stood a
/// screen of blank under the text until it was closed and opened again,
/// by which time the view had been laid out at its real width (David,
/// 2026-10-24: "expanding some boxes in chat creates a huge, vertical
/// blank area"). A label measures height for width honestly, as the OUT
/// block learned (`chatdoc::ansi_label`).
fn thought_body(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .attributes(&no_hyphens())
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        // Its natural width is a line's, not the whole thought's: the
        // column decides how wide it is.
        .max_width_chars(40)
        .xalign(0.0)
        .hexpand(true)
        .selectable(true)
        .focusable(false)
        .css_classes(["dim-label"])
        .build()
}

/// What a command's step printed: its content's text, the adapter's
/// terminal capture when the content is only the terminal, and for the
/// IDE's own command tools what the command printed rather than the JSON
/// the agent was answered in.
fn step_command_output(step: &Step, content: &[ToolCallContent]) -> String {
    let mut output = content
        .iter()
        .filter_map(|item| match item {
            ToolCallContent::Content(block) => result_text(&block.content),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if output.trim().is_empty() {
        if let Some(text) = &step.terminal {
            output = text.clone();
        }
    }
    mcp_tool_name(step.key())
        .filter(|name| is_ide_command_tool(name))
        .and_then(|_| command_console_text(&output))
        .unwrap_or(output)
}

/// The text of a step's result as it is drawn, which is as itself and not
/// as Markdown: out of the code fence the adapter puts a failure's words
/// in, and the tag Claude Code puts its own in, which were drawn as three
/// backticks above and below "Unable to verify if domain …" (2026-12-24).
fn result_text(block: &ContentBlock) -> Option<String> {
    content_text(block).map(|text| unwrapped(&text).to_string())
}

/// `text` from inside the one fence, and the `<tool_use_error>`, that hold
/// all of it, or as it is when nothing does.
fn unwrapped(text: &str) -> &str {
    let fenced = || {
        let (open, rest) = text.trim().split_once('\n')?;
        let ticks = open.len() - open.trim_start_matches('`').len();
        let (inner, close) = rest.rsplit_once('\n')?;
        let closes = |line: &str| {
            let line = line.trim_end();
            line.len() >= ticks && line.bytes().all(|b| b == b'`')
        };
        let one = ticks >= 3
            && !open[ticks..].contains('`')
            && closes(close)
            && !inner.lines().any(closes);
        one.then_some(inner)
    };
    let text = fenced().unwrap_or(text);
    text.trim()
        .strip_prefix("<tool_use_error>")
        .and_then(|rest| rest.strip_suffix("</tool_use_error>"))
        .unwrap_or(text)
}

/// Whether a step has anything to open onto.
pub(super) fn step_has_content(step: &Step) -> bool {
    let Some(content) = step.content.as_ref() else {
        return false;
    };
    if is_command_call(step.kind, step.key()) {
        return true;
    }
    content.iter().any(|item| match item {
        ToolCallContent::Diff(_) => true,
        ToolCallContent::Content(block) => content_text(&block.content).is_some(),
        _ => false,
    })
}

/// What an answer whose start was not kept says above its words.
const CUT_ANSWER: &str =
    "… its start was not kept: the saved conversation outgrew its limit, and its oldest part went";

/// `text`, an answer's words from a point after its start, with an opening
/// fence put back when they begin inside a code block — or `None` when
/// they do not. Told by the fences: a text that begins inside a block meets
/// that block's closing fence first, bare, and then reads every fence after
/// it the wrong way round, so either an opening fence (one with an info
/// string) turns up where a closing one should, or a block is left open at
/// the end of an answer that closed it.
fn reopened_fence(text: &str) -> Option<String> {
    let mut first: Option<(char, usize, bool)> = None;
    let mut open: Option<(char, usize)> = None;
    let mut inverted = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((mark, length)) = crate::mdx::fence_of(trimmed) else {
            continue;
        };
        let bare = trimmed.trim_start_matches(mark).trim().is_empty();
        first.get_or_insert((mark, length, bare));
        match open {
            Some((m, l)) if m == mark && length >= l => {
                if bare {
                    open = None;
                } else {
                    inverted = true;
                }
            }
            Some(_) => {}
            None => open = Some((mark, length)),
        }
    }
    let (mark, length, bare) = first?;
    (bare && (inverted || open.is_some()))
        .then(|| format!("{}\n{text}", mark.to_string().repeat(length)))
}

/// An answer's head drawn, with the whole answer it was clipped from when
/// there is more of it.
fn draw_answer(doc: &crate::markdown_view::Incremental, head: &str, whole: Option<&str>) {
    match whole {
        Some(whole) => doc.set_clipped(head, whole),
        None => doc.set_text(head),
    }
}

#[cfg(test)]
mod tests {
    /// A failure's words are drawn out of what wraps them; a result that
    /// only has a fence in it, or two, is left as it is.
    #[test]
    fn a_results_wrapping_is_not_drawn() {
        use super::unwrapped;
        assert_eq!(
            unwrapped("```\nUnable to verify if domain x is safe to fetch.\n```"),
            "Unable to verify if domain x is safe to fetch."
        );
        assert_eq!(
            unwrapped("```\n<tool_use_error>This call has not run.</tool_use_error>\n```"),
            "This call has not run."
        );
        assert_eq!(unwrapped("````\na\n```\nb\n````\n"), "a\n```\nb");
        for whole in [
            "plain",
            "",
            "```",
            "```\na\n```\nthen\n```\nb\n```",
            "before\n```\na\n```",
            "```\nnever closed",
        ] {
            assert_eq!(unwrapped(whole), whole);
        }
    }

    /// Words that begin inside a code block get its fence back; words that
    /// begin in prose, however many blocks follow, are left as they are.
    #[test]
    fn a_cut_answer_inside_a_code_block_gets_its_fence_back() {
        use super::reopened_fence;
        // Cut mid-block, nothing after: the block is left open.
        assert_eq!(
            reopened_fence("let x = 1;\n```\nThat sets x.\n").as_deref(),
            Some("```\nlet x = 1;\n```\nThat sets x.\n")
        );
        // Cut mid-block, a block after: its opening fence turns up where a
        // closing one should.
        assert_eq!(
            reopened_fence("x = 1\n```\nThen:\n```rust\nlet y = 2;\n```\n")
                .as_deref()
                .map(|text| text.starts_with("```\nx = 1")),
            Some(true)
        );
        // A longer fence is given back as long.
        assert!(reopened_fence("a\n````\nb\n")
            .unwrap()
            .starts_with("````\na"));
        // Begun in prose.
        assert_eq!(
            reopened_fence("and so on.\n```rust\nlet y = 2;\n```\n"),
            None
        );
        assert_eq!(reopened_fence("and so on.\n```\nplain\n```\nDone.\n"), None);
        assert_eq!(reopened_fence("no code at all"), None);
    }

    use gtk::prelude::*;

    /// A thought's body is as tall as its text at the width it is given,
    /// before it has ever been laid out: at a chat column's width, a
    /// fraction of what it needs a few characters wide. A text view gave
    /// the same tall answer at any width until it had been allocated.
    #[test]
    fn a_thought_measures_its_height_at_the_width_it_is_given() {
        crate::gtk_test::on_gtk_thread("thought height: no display — skipped", || {
            let text = "The row stood a screen of blank under the text. ".repeat(40);
            let body = super::thought_body(&text);
            let (narrow, _, _, _) = body.measure(gtk::Orientation::Vertical, 60);
            let (column, _, _, _) = body.measure(gtk::Orientation::Vertical, 360);
            assert!(column > 0);
            assert!(
                column * 4 < narrow,
                "{column}px at 360 wide against {narrow}px at 60: the width is not honoured"
            );
        });
    }
}
