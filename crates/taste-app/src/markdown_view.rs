//! Full-quality markdown rendering: pulldown-cmark events → native GTK
//! widgets (real heading sizes, bulleted lists, code cards, pictures).
//! Inline code copies on click; code blocks carry a copy button.
//! Read-only by design — editing happens in the source view.
//!
//! **Images** (David, 2026-09-21: "Markdown previews should support
//! images") come in two kinds, told apart by their source. A relative
//! path is a file beside the document, read through the same files
//! service the document came through — which is the VM's keeper when the
//! checkout is in a VM — decoded off the main thread, and shown as a
//! picture scaled down to the column. An `http(s)` source is NOT fetched:
//! the host contacting a URL a project chose is a host-side request on
//! project-controlled input, which is the line ENVIRONMENTS.md draws, so
//! it is drawn as a link the reader can open on purpose. A document with
//! no base to resolve against keeps the alt text. An image in a table's
//! cell is that cell's, picture or words.

use adw::prelude::*;
use gtk::glib;
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::cell::RefCell;
use std::path::{Component, PathBuf};
use std::rc::Rc;

/// A run of prose this long ends before its next heading (`render`).
const RUN_AT_HEADING: usize = 1500;

/// A run of prose this long ends after its next paragraph or list.
const RUN_MOST: usize = 4000;

/// Where a document stands: its directory, read through the files
/// service the document itself came through, and the checkout that
/// bounds it. Relative image paths resolve against it, and so do links
/// to files — `[the tree](crates/taste-app/src/filetree.rs)`, or
/// `../README.md#L20` — which open in the editor through `open_file`
/// instead of going nowhere (David, 2026-09-22: "links that map to file
/// paths (relative to project root or current file directly) should open
/// the files rather than copy the string"). A path that climbs out of the
/// checkout is neither an image nor a file to open, whatever it names.
#[derive(Clone)]
pub struct DocumentBase {
    pub files: taste_core::files::Files,
    pub dir: PathBuf,
    pub root: PathBuf,
    /// Open a file of this checkout in the editor, at a place when given:
    /// a line, a PDF's page (`taste_core::anchor`).
    pub open_file: Rc<dyn Fn(PathBuf, Option<taste_core::anchor::Anchor>)>,
}

impl DocumentBase {
    /// A link's target as a file of this checkout and a place in it, when
    /// the link is a path and not a URL: `path`, `path#L12`, `path#12`,
    /// `path:12`, or a PDF's `path#page=3` (`taste_core::anchor`).
    /// Resolved like an image source, against the document's directory or
    /// the root for a leading slash.
    pub(crate) fn resolve_link(
        &self,
        href: &str,
    ) -> Option<(PathBuf, Option<taste_core::anchor::Anchor>)> {
        if href.contains("://") || href.starts_with("mailto:") {
            return None;
        }
        if href.starts_with('#') {
            return None;
        }
        let (path_part, at) = taste_core::anchor::split_reference(href);
        if path_part.is_empty() {
            return None;
        }
        self.resolve(path_part).map(|path| (path, at))
    }

    /// The file a markdown image source names, or `None` when it is not a
    /// file of this checkout: a URL, or a path that leaves the root.
    pub(crate) fn resolve(&self, source: &str) -> Option<PathBuf> {
        if source.contains("://") || source.starts_with("data:") {
            return None;
        }
        let source = percent_decode(source.split(['?', '#']).next().unwrap_or(source));
        // A leading slash is the checkout's root, as a README spells it —
        // unless what follows already names a path in the checkout, which
        // is how an agent that has just written a file names it: its
        // absolute path where it works. Joined onto the root again, that
        // came out as the root twice over and an image that "could not be
        // read" (2026-10-19).
        let joined = if PathBuf::from(&source).starts_with(&self.root) {
            PathBuf::from(&source)
        } else if source.starts_with('/') {
            self.root.join(source.trim_start_matches('/'))
        } else {
            self.dir.join(&source)
        };
        // Lexically, since the path may be in a VM and cannot be
        // canonicalized here; `..` is folded and a climb past the root is
        // refused.
        let mut normalized = PathBuf::new();
        for component in joined.components() {
            match component {
                Component::ParentDir => {
                    normalized.pop();
                }
                Component::CurDir => {}
                other => normalized.push(other),
            }
        }
        normalized.starts_with(&self.root).then_some(normalized)
    }
}

/// `%20` and friends, as a markdown source spells a path with spaces.
pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() && text.is_char_boundary(i + 3) {
            if let Ok(value) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Render `text` to a widget tree. `on_link` receives activated http(s)
/// links (the caller decides how to open them).
pub fn render(text: &str, on_link: Rc<dyn Fn(&str)>) -> gtk::Widget {
    render_full(text, on_link, None, None)
}

/// What a rendering still has on its way: its pictures read and decoded,
/// its diagrams drawn. A caller that keeps the previous rendering on
/// screen until the next is whole — the editor's preview — asks to be
/// told when this is nothing ([`Readiness::when_ready`]); each piece of
/// work holds a [`Hold`] and lets go when it lands, or fails.
#[derive(Clone, Default)]
pub struct Readiness(Rc<ReadinessState>);

#[derive(Default)]
struct ReadinessState {
    pending: std::cell::Cell<usize>,
    on_ready: RefCell<Option<Box<dyn FnOnce()>>>,
}

impl Readiness {
    /// One more piece of work on its way.
    pub fn hold(&self) -> Hold {
        self.0.pending.set(self.0.pending.get() + 1);
        Hold(self.clone())
    }

    /// Run `ready` once nothing is on its way: now, if nothing is.
    pub fn when_ready(&self, ready: impl FnOnce() + 'static) {
        if self.0.pending.get() == 0 {
            ready();
        } else {
            *self.0.on_ready.borrow_mut() = Some(Box::new(ready));
        }
    }
}

/// A piece of a rendering's work, outstanding until dropped.
pub struct Hold(Readiness);

impl Drop for Hold {
    fn drop(&mut self) {
        let state = &(self.0).0;
        let left = state.pending.get().saturating_sub(1);
        state.pending.set(left);
        if left == 0 {
            if let Some(ready) = state.on_ready.borrow_mut().take() {
                // Not inside whatever is dropping the hold: a widget's
                // callback, mid-update.
                glib::idle_add_local_once(ready);
            }
        }
    }
}

/// [`render`] with a place when the document has one, so its paths open
/// and its images show.
pub fn render_in(text: &str, on_link: Rc<dyn Fn(&str)>, base: Option<DocumentBase>) -> gtk::Widget {
    render_full(text, on_link, base, None)
}

/// `text` laid out as the blocks it is drawn as ([`Item`]), with no
/// widget made: what a rendering builds ([`render_full`]), and what an
/// incremental one compares with what it has built ([`Incremental`]).
fn layout(text: &str, images: Option<&DocumentBase>) -> Vec<Item> {
    let items: RefCell<Vec<Item>> = RefCell::new(Vec::new());

    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    // The events whole, so each list is counted before it is drawn
    // (`list_shapes`): its widest number is its last item's.
    let events: Vec<Event> = Parser::new_ext(text, options).collect();
    let mut shapes = list_shapes(&events).into_iter();

    // Inline accumulation: Pango markup plus the code-span texts backing
    // the clickable copy links.
    let mut markup = String::new();
    let mut spans: Vec<String> = Vec::new();
    let mut heading: Option<HeadingLevel> = None;
    let mut code_block: Option<String> = None;
    // The fence's info string: `mermaid` makes the block a diagram.
    let mut code_info = String::new();
    // Each open list's next number, for an ordered one, and its widest.
    let mut list_stack: Vec<(Option<u64>, Option<u64>)> = Vec::new();
    let mut quote_depth: usize = 0;
    // Tables: the column alignments and the rows, the first row the head,
    // rendered as a grid of labels (`table_card`).
    // The pictures of the table being read, each with its cell.
    let mut table_pictures: Vec<CellPicture> = Vec::new();
    let mut table: Option<(Vec<pulldown_cmark::Alignment>, Vec<Vec<String>>)> = None;
    // Inside a markdown link the text is the link's, and a link made of
    // a code span there would nest one <a> in another.
    let mut in_link = false;
    // Inside an image: its source and the alt text accumulating, until
    // the end decides what the image becomes.
    let mut image: Option<(String, String)> = None;

    // Prose is set as RUNS: consecutive headings, paragraphs, and list
    // items share one label, so a selection can cross from one to the
    // next. GTK cannot carry a selection from one label into another, and
    // a label per paragraph made "select these three bullets" impossible
    // (David, 2026-10-09: "I often can't select text that spans multiple
    // paragraphs (or even bullets) in the chat or Markdown preview"). A
    // block that is a widget of its own — code, a table, a picture, a
    // rule — or a quote's indent ends the run.
    //
    // A block joins the run when it ends (`end_block`); the run becomes a
    // label when something that is not prose interrupts it, or the
    // document ends (`flush`, which ends the open block first).
    //
    // And when it has grown long: before a heading once it holds
    // `RUN_AT_HEADING` bytes of markup, and after a paragraph, a list, or
    // a list's item, none deeper than a top-level item, once it holds
    // `RUN_MOST`. A label draws
    // itself whole for every change of its selection, so a document of one
    // run — ARCHITECTURE.md's prose was a single label of 37,556
    // characters — took 370ms a frame to select in, and the whole window
    // waited on it (David, 2026-10-13: "selecting text in a MD preview
    // seems to be really slow and bog down the entire UI"). A section is
    // where a selection rarely crosses; a short document, a chat answer
    // with headings among them, stays one run.
    let run: RefCell<(String, Option<Block>)> = RefCell::new((String::new(), None));
    let end_block = |markup: &mut String, heading: &mut Option<HeadingLevel>, block: Block| {
        let level = heading.take();
        if markup.trim().is_empty() {
            markup.clear();
            return;
        }
        let block = if level.is_some() {
            Block::Heading
        } else {
            block
        };
        let mut run = run.borrow_mut();
        let (text, last) = &mut *run;
        if let Some(last) = *last {
            text.push('\n');
            text.push_str(gap(last, block));
        }
        match level {
            Some(level) => {
                let (size, weight) = heading_type(level);
                text.push_str(&format!(
                    "<span font_size=\"{size}\" weight=\"{weight}\">{markup}</span>"
                ));
            }
            None => text.push_str(markup),
        }
        markup.clear();
        *last = Some(block);
    };
    let flush = |markup: &mut String,
                 spans: &mut Vec<String>,
                 heading: &mut Option<HeadingLevel>,
                 quote_depth: usize| {
        end_block(markup, heading, Block::Paragraph);
        let (markup, _) = std::mem::take(&mut *run.borrow_mut());
        if markup.trim().is_empty() {
            spans.clear();
            return;
        }
        items.borrow_mut().push(Item::Run {
            markup,
            spans: std::mem::take(spans),
            quote_depth,
        });
    };

    for event in events {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    if run.borrow().0.len() >= RUN_AT_HEADING {
                        flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    }
                    heading = Some(level);
                }
                Tag::CodeBlock(kind) => {
                    flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    code_info = match kind {
                        CodeBlockKind::Fenced(info) => info.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    code_block = Some(String::new());
                }
                Tag::List(start) => {
                    // The text before a list — a paragraph, or the item a
                    // nested list belongs to — ends here; the list goes on
                    // in the same run.
                    end_block(&mut markup, &mut heading, Block::Item);
                    let widest = shapes.next().and_then(|shape| shape.widest());
                    list_stack.push((start, widest));
                }
                Tag::Item => {
                    let depth = list_stack.len().saturating_sub(1);
                    markup.push_str(&"    ".repeat(depth));
                    match list_stack.last_mut() {
                        Some((Some(n), widest)) => {
                            // Right-aligned on the period, in tabular
                            // figures, so the list's first lines start
                            // their text at one place: 9 under 10 is a
                            // figure space and a 9. A label cannot hang
                            // an indent, so a wrapped line still starts
                            // under the number.
                            let pad = figure_pad(*n, widest.unwrap_or(*n));
                            markup.push_str(&format!(
                                "<span font_features=\"tnum\">{pad}{n}.</span> "
                            ));
                            *n += 1;
                        }
                        _ => markup.push_str("• "),
                    }
                }
                Tag::BlockQuote(_) => {
                    flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    quote_depth += 1;
                }
                // In a table, the cell's: a cell is markup of its own, and
                // its emphasis written into the paragraph instead left the
                // cell plain and the tags outside the table.
                Tag::Emphasis | Tag::Strong | Tag::Strikethrough => {
                    let open = cell_tag(&tag);
                    match table
                        .as_mut()
                        .and_then(|(_, r)| r.last_mut())
                        .and_then(|r| r.last_mut())
                    {
                        Some(cell) => cell.push_str(open),
                        None => markup.push_str(open),
                    }
                }
                // A link in a cell keeps its words, and is not one.
                Tag::Link { .. } if table.is_some() => in_link = true,
                Tag::Link { dest_url, .. } => {
                    in_link = true;
                    markup.push_str(&format!(
                        "<a href=\"{}\">",
                        glib::markup_escape_text(&dest_url)
                    ));
                }
                Tag::Image { dest_url, .. } => image = Some((dest_url.to_string(), String::new())),
                Tag::Table(alignments) => {
                    flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    table = Some((alignments, Vec::new()));
                }
                Tag::TableRow | Tag::TableHead => {
                    if let Some((_, rows)) = table.as_mut() {
                        rows.push(Vec::new());
                    }
                }
                Tag::TableCell => {
                    if let Some(row) = table.as_mut().and_then(|(_, r)| r.last_mut()) {
                        row.push(String::new());
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) | TagEnd::Paragraph => {
                    let block = if list_stack.is_empty() {
                        Block::Paragraph
                    } else {
                        Block::Item
                    };
                    end_block(&mut markup, &mut heading, block);
                    // Inside a top-level item too: one bullet of many
                    // paragraphs was a label of 14,097 characters.
                    if list_stack.len() <= 1 && run.borrow().0.len() >= RUN_MOST {
                        flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    }
                }
                TagEnd::Item => {
                    end_block(&mut markup, &mut heading, Block::Item);
                    // Between the items of a list that is not inside
                    // another, too: a long list is a run of its own, and
                    // its numbering is the list's, not the label's.
                    if list_stack.len() == 1 && run.borrow().0.len() >= RUN_MOST {
                        flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(code) = code_block.take() {
                        items.borrow_mut().push(Item::Code {
                            code: code.trim_end_matches('\n').to_string(),
                            info: code_info.clone(),
                            open: false,
                            whole: None,
                            cut: false,
                        });
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() && run.borrow().0.len() >= RUN_MOST {
                        flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush(&mut markup, &mut spans, &mut heading, quote_depth);
                    quote_depth = quote_depth.saturating_sub(1);
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    let close = cell_end_tag(&tag);
                    match table
                        .as_mut()
                        .and_then(|(_, r)| r.last_mut())
                        .and_then(|r| r.last_mut())
                    {
                        Some(cell) => cell.push_str(close),
                        None => markup.push_str(close),
                    }
                }
                TagEnd::Link if table.is_some() => in_link = false,
                TagEnd::Link => {
                    in_link = false;
                    markup.push_str("</a>");
                }
                TagEnd::Image => {
                    if let Some((source, alt)) = image.take() {
                        let file = images.and_then(|base| base.resolve(&source));
                        // In a table, its cell's: put in the document as it
                        // was read, a table's pictures stood loose above it
                        // over an empty row (2026-12-31).
                        if let Some((_, rows)) = table.as_mut() {
                            let row = rows.len().saturating_sub(1);
                            let Some(cells) = rows.last_mut() else {
                                continue;
                            };
                            let column = cells.len().saturating_sub(1);
                            match (file, cells.last_mut()) {
                                (Some(path), Some(_)) => table_pictures.push(CellPicture {
                                    cell: (row, column),
                                    path,
                                    alt,
                                }),
                                (None, Some(text)) => text.push_str(&format!(
                                    "<i>[image: {}]</i>",
                                    glib::markup_escape_text(if alt.is_empty() {
                                        &source
                                    } else {
                                        &alt
                                    })
                                )),
                                _ => {}
                            }
                            continue;
                        }
                        match file {
                            // Not in a link, whose words these are: a block
                            // of its own would end the run inside the `<a>`.
                            Some(path) if !in_link => {
                                flush(&mut markup, &mut spans, &mut heading, quote_depth);
                                items.borrow_mut().push(Item::Picture { path, alt });
                            }
                            _ if (source.starts_with("http://")
                                || source.starts_with("https://"))
                                && !in_link =>
                            {
                                // A link the reader opens on purpose, never
                                // a fetch the document makes for them.
                                markup.push_str(&format!(
                                    "<i>[image: <a href=\"{}\">{}</a>]</i>",
                                    glib::markup_escape_text(&source),
                                    glib::markup_escape_text(if alt.is_empty() {
                                        &source
                                    } else {
                                        &alt
                                    })
                                ));
                            }
                            _ => {
                                markup.push_str(&format!(
                                    "<i>[image: {}]</i>",
                                    glib::markup_escape_text(&alt)
                                ));
                            }
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some((alignments, rows)) = table.take() {
                        items.borrow_mut().push(Item::Table {
                            alignments,
                            rows,
                            pictures: std::mem::take(&mut table_pictures),
                        });
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some((_, alt)) = image.as_mut() {
                    alt.push_str(&text);
                } else if let Some(code) = code_block.as_mut() {
                    code.push_str(&text);
                } else if let Some(cell) = table
                    .as_mut()
                    .and_then(|(_, r)| r.last_mut())
                    .and_then(|r| r.last_mut())
                {
                    cell.push_str(&glib::markup_escape_text(&text));
                } else {
                    markup.push_str(&glib::markup_escape_text(&text));
                }
            }
            Event::Code(code) => {
                // A table cell's code is the cell's, as its text is: a
                // code span that went to the markup instead leaked every
                // `id` and `path` of a backlog table out of the grid and
                // into the paragraph after it, as one run of copy links,
                // while the cells lost them.
                if let Some(cell) = table
                    .as_mut()
                    .and_then(|(_, r)| r.last_mut())
                    .and_then(|r| r.last_mut())
                {
                    cell.push_str(&cell_code(&code));
                    continue;
                }
                // Inside a link, the link's: code is how an agent writes a
                // path it links to (`[`src/a.rs`](src/a.rs)`), and a copy
                // link of its own inside that one was a second `<a>` in the
                // first, which a label cannot nest. It lost the first's end,
                // and the rest of the answer was drawn as one link, every
                // paragraph of it underlined (2026-12-06).
                if in_link {
                    markup.push_str(&format!("<tt>{}</tt>", glib::markup_escape_text(&code)));
                    continue;
                }
                // A URL written as code is the URL: a link to it, which a
                // click opens and the label's menu copies as itself.
                let bare = code.trim();
                if (bare.starts_with("https://") || bare.starts_with("http://"))
                    && !bare.contains(char::is_whitespace)
                    && !in_link
                {
                    markup.push_str(&format!(
                        "<a href=\"{0}\" title=\"{0}\"><tt>{1}</tt></a>",
                        glib::markup_escape_text(bare),
                        glib::markup_escape_text(&code)
                    ));
                    continue;
                }
                // Inline code: click to copy (rendered as a quiet link).
                // The link's address is the code itself, so the label's own
                // "Copy Link Address" copies the code: an index there was
                // what it copied, `copy:0` (2026-10-22). A click finds the
                // address among the run's code spans ([`is_copy_span`]).
                spans.push(code.to_string());
                markup.push_str(&format!(
                    "<a href=\"{}\" title=\"Click to copy\"><tt>{}</tt></a>",
                    glib::markup_escape_text(&code),
                    glib::markup_escape_text(&code)
                ));
            }
            Event::SoftBreak => markup.push(' '),
            Event::HardBreak => markup.push('\n'),
            Event::Rule => {
                flush(&mut markup, &mut spans, &mut heading, quote_depth);
                items.borrow_mut().push(Item::Rule);
            }
            Event::TaskListMarker(done) => {
                markup.push_str(if done { "☑ " } else { "☐ " });
            }
            _ => {}
        }
    }
    flush(&mut markup, &mut spans, &mut heading, quote_depth);
    let mut items = items.into_inner();
    // A fence not yet closed — an answer still streaming — is code as it
    // stands, never a diagram drawn again at every line.
    let fences = text
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("```") || line.starts_with("~~~")
        })
        .count();
    if fences % 2 == 1 {
        if let Some(Item::Code { open, .. }) = items.last_mut() {
            *open = true;
        }
    }
    items
}

/// One block of a document as [`layout`] lays it out, before a widget is
/// made of it.
#[derive(Debug, Clone, PartialEq)]
enum Item {
    /// A run of prose: one label's markup, its code spans' texts (the
    /// copy links), and how deep in quotes it stands.
    Run {
        markup: String,
        spans: Vec<String>,
        quote_depth: usize,
    },
    /// A block of code — a diagram when `info` names Mermaid and the
    /// fence has closed (`open` while it has not). `whole` is the block as
    /// the document has it when what is drawn is less: a clipped answer's
    /// head ends inside the block ([`Incremental::set_clipped`]), and the
    /// copy button copies the block, not the part of it shown.
    Code {
        code: String,
        info: String,
        open: bool,
        whole: Option<String>,
        /// Its start is not in the text: the document begins inside it
        /// ([`Incremental::starts_inside_code`]), so it cannot be copied
        /// whole.
        cut: bool,
    },
    Table {
        alignments: Vec<pulldown_cmark::Alignment>,
        rows: Vec<Vec<String>>,
        pictures: Vec<CellPicture>,
    },
    /// A picture of the document's own checkout.
    Picture {
        path: PathBuf,
        alt: String,
    },
    Rule,
}

/// A picture in a table: its cell's row and column, and what it is.
#[derive(Debug, Clone, PartialEq)]
struct CellPicture {
    cell: (usize, usize),
    path: PathBuf,
    alt: String,
}

/// The most a picture is tall in a chat answer, where a full page's
/// screenshot would push the words around it off the screen; a click opens
/// it whole.
const PICTURE_TALLEST: i32 = 480;

/// What a document's links answer to, for building its items.
#[derive(Clone)]
struct Context {
    on_link: Rc<dyn Fn(&str)>,
    images: Option<DocumentBase>,
    /// The most a picture is tall, when there is a most.
    tallest: Option<i32>,
}

impl Context {
    /// A picture of the document's: the one already drawn of the same file
    /// when `spare` has it, else a new one. A table is built again at every
    /// row that streams into it, and its pictures would be read and decoded
    /// again each time.
    fn picture(
        &self,
        path: &std::path::Path,
        alt: &str,
        readiness: Option<&Readiness>,
        spare: &mut Vec<(PathBuf, gtk::Widget)>,
    ) -> gtk::Widget {
        if let Some(at) = spare.iter().position(|(had, _)| had == path) {
            return spare.remove(at).1;
        }
        let Some(base) = self.images.as_ref() else {
            return gtk::Label::new(Some(alt)).upcast();
        };
        let picture = picture_that(
            base,
            path.to_path_buf(),
            alt,
            readiness.map(Readiness::hold),
            true,
        );
        crate::steady::Steady::new(&picture, self.tallest).upcast()
    }
}

/// Take `widget` out of what holds it, so it can stand somewhere else.
fn take_out(widget: &gtk::Widget) {
    let Some(parent) = widget.parent() else {
        return;
    };
    if parent.is::<crate::steady::Steady>() {
        widget.unparent();
    } else if let Some(holder) = parent.downcast_ref::<gtk::Box>() {
        holder.remove(widget);
    }
}

/// An item's widget, and for a run its label and its code spans, which a
/// run grown in place is given anew.
struct Built {
    item: Item,
    widget: gtk::Widget,
    run: Option<(gtk::Label, Rc<RefCell<Vec<String>>>)>,
    /// The pictures in it, by their files.
    pictures: Vec<(PathBuf, gtk::Widget)>,
}

/// `item`'s widget, with the pictures it can use of `spare`, the ones a
/// drawing it replaces had.
fn build(
    item: &Item,
    context: &Context,
    readiness: Option<&Readiness>,
    spare: &mut Vec<(PathBuf, gtk::Widget)>,
) -> Built {
    let mut run = None;
    let mut pictures = Vec::new();
    let widget: gtk::Widget = match item {
        Item::Run {
            markup,
            spans,
            quote_depth,
        } => {
            let label = gtk::Label::builder()
                .use_markup(true)
                .label(markup.as_str())
                .wrap(true)
                .max_width_chars(40)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .selectable(true)
                .build();
            crate::doc_select::copies_across(&label);
            if *quote_depth > 0 {
                label.set_margin_start(14 * *quote_depth as i32);
                label.add_css_class("dim-label");
            }
            let span_texts = Rc::new(RefCell::new(spans.clone()));
            let on_link = context.on_link.clone();
            let base = context.images.clone();
            {
                let span_texts = span_texts.clone();
                label.connect_activate_link(move |label, href| {
                    if is_copy_span(&span_texts.borrow(), href) {
                        if crate::copy::whole(label, href).is_ok() {
                            crate::copy::toast(label.upcast_ref(), "Copied");
                        }
                        return glib::Propagation::Stop;
                    }
                    if href.starts_with("http://") || href.starts_with("https://") {
                        on_link(href);
                        return glib::Propagation::Stop;
                    }
                    // A path of this checkout: the file, in the editor.
                    if let Some(base) = &base {
                        if let Some((path, at)) = base.resolve_link(href) {
                            (base.open_file)(path, at);
                        }
                    }
                    glib::Propagation::Stop // anything else goes nowhere
                });
            }
            run = Some((label.clone(), span_texts));
            label.upcast()
        }
        Item::Code {
            code,
            info,
            open,
            whole,
            cut,
        } => {
            let copies = if *cut {
                Err(CUT_BLOCK.to_string())
            } else {
                Ok(whole.as_deref().unwrap_or(code).to_string())
            };
            let card = code_card(code, copies, true);
            if !*open && crate::mermaid::is_mermaid(info) {
                // The block as code stays the fallback: a diagram that does
                // not parse is shown as written, with the reason under it.
                let diagram = crate::mermaid::diagram(code, card, readiness.map(Readiness::hold));
                crate::steady::Steady::new(&diagram, None).upcast()
            } else {
                card
            }
        }
        Item::Table {
            alignments,
            rows,
            pictures: cells,
        } => {
            let mut placed = Vec::new();
            for CellPicture { cell, path, alt } in cells {
                let picture = context.picture(path, alt, readiness, spare);
                pictures.push((path.clone(), picture.clone()));
                placed.push((*cell, picture));
            }
            table_card(alignments, rows, placed)
        }
        Item::Picture { path, alt } => {
            let picture = context.picture(path, alt, readiness, spare);
            pictures.push((path.clone(), picture.clone()));
            picture
        }
        Item::Rule => gtk::Separator::new(gtk::Orientation::Horizontal).upcast(),
    };
    Built {
        item: item.clone(),
        widget,
        run,
        pictures,
    }
}

/// The box a document's blocks stand in.
fn document_box() -> gtk::Box {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_top(16);
    root.set_margin_bottom(16);
    root.set_margin_start(16);
    root.set_margin_end(16);
    // A selection runs through all of it, not one label's worth.
    crate::doc_select::install(&root);
    root
}

fn render_full(
    text: &str,
    on_link: Rc<dyn Fn(&str)>,
    images: Option<DocumentBase>,
    readiness: Option<&Readiness>,
) -> gtk::Widget {
    let root = document_box();
    let context = Context {
        on_link,
        images,
        tallest: None,
    };
    for item in layout(text, context.images.as_ref()) {
        root.append(&build(&item, &context, readiness, &mut Vec::new()).widget);
    }
    root.upcast()
}

/// A document drawn as it grows — an answer as it streams — without what
/// is drawn moving (David, 2026-10-21: "process MD in chat as it comes in,
/// but without jitter from reformatting/reflowing existing chunks"). Each
/// new text is laid out whole ([`layout`]) and compared, block by block,
/// with what is built: a block that has not changed keeps its widget; the
/// first that has, when it is a run of prose — the paragraph being
/// written, joined to the ones before it — is given its new markup in the
/// same label, whose lines above the change wrap as they did; what follows
/// is built. A block that has ended does not change, so only the bottom of
/// the document ever moves, and it is what [`render_in`] draws of the same
/// text, widget for widget.
pub struct Incremental {
    pub root: gtk::Box,
    context: Context,
    built: RefCell<Vec<Built>>,
    /// The text begins inside a code block whose start is not in it
    /// ([`Incremental::starts_inside_code`]).
    starts_cut: std::cell::Cell<bool>,
}

impl Incremental {
    pub fn new(on_link: Rc<dyn Fn(&str)>, images: Option<DocumentBase>) -> Self {
        Self {
            root: document_box(),
            context: Context {
                on_link,
                images,
                tallest: Some(PICTURE_TALLEST),
            },
            built: RefCell::new(Vec::new()),
            starts_cut: std::cell::Cell::new(false),
        }
    }

    /// The text this draws begins inside a code block, its opening fence
    /// given back by the caller: that first block's copy refuses, since
    /// what it holds is not the whole block.
    pub fn starts_inside_code(&self, cut: bool) {
        self.starts_cut.set(cut);
    }

    /// Draw `text`, keeping what is drawn of it already.
    pub fn set_text(&self, text: &str) {
        let items = layout(text, self.context.images.as_ref());
        self.set_items(items);
    }

    /// Draw `head`, the start of `whole` that a long answer is clipped to,
    /// with each code block copying the block as `whole` has it: the head
    /// may end inside one, closed there, and its copy button copied only
    /// the lines shown (David, 2026-11-06: "This copy button should copy
    /// the entire response").
    pub fn set_clipped(&self, head: &str, whole: &str) {
        let mut items = layout(head, self.context.images.as_ref());
        if head != whole {
            with_whole_blocks(&mut items, &code_blocks(whole));
        }
        self.set_items(items);
    }

    fn set_items(&self, mut items: Vec<Item>) {
        if self.starts_cut.get() {
            if let Some(Item::Code { cut, .. }) = items.first_mut() {
                *cut = true;
            }
        }
        let mut built = self.built.borrow_mut();
        let mut kept = built
            .iter()
            .zip(&items)
            .take_while(|(built, item)| built.item == **item)
            .count();
        // The run being written: its label given the run's new markup.
        if let (Some(old), Some(new)) = (built.get_mut(kept), items.get(kept)) {
            if let (
                Item::Run {
                    quote_depth: was, ..
                },
                Item::Run {
                    markup,
                    spans,
                    quote_depth: is,
                },
                Some((label, span_texts)),
            ) = (&old.item, new, &old.run)
            {
                if was == is {
                    label.set_markup(markup);
                    *span_texts.borrow_mut() = spans.clone();
                    old.item = new.clone();
                    kept += 1;
                }
            }
        }
        let mut spare = Vec::new();
        for gone in built.drain(kept..) {
            self.root.remove(&gone.widget);
            for (path, picture) in gone.pictures {
                take_out(&picture);
                spare.push((path, picture));
            }
        }
        for item in &items[kept..] {
            let made = build(item, &self.context, None, &mut spare);
            self.root.append(&made.widget);
            built.push(made);
        }
    }
}

/// The text of each code block in `text`, in order, as [`layout`] takes it.
fn code_blocks(text: &str) -> Vec<String> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => open = Some(String::new()),
            Event::Text(text) => {
                if let Some(code) = open.as_mut() {
                    code.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(code) = open.take() {
                    blocks.push(code.trim_end_matches('\n').to_string());
                }
            }
            _ => {}
        }
    }
    if let Some(code) = open {
        blocks.push(code.trim_end_matches('\n').to_string());
    }
    blocks
}

/// Give each code block among `items` the same block of the whole
/// document, `whole[i]` for the `i`th, where it is more than is drawn.
fn with_whole_blocks(items: &mut [Item], whole: &[String]) {
    let codes = items.iter_mut().filter_map(|item| match item {
        Item::Code { code, whole, .. } => Some((code, whole)),
        _ => None,
    });
    for ((code, slot), full) in codes.zip(whole) {
        if full != code {
            *slot = Some(full.clone());
        }
    }
}

/// What a block of prose was, for the space above the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Paragraph,
    Heading,
    Item,
}

/// The space between two blocks of a run, as an empty line of the given
/// size: what the box's spacing was when each block was a label of its
/// own, about ten pixels, and less between the items of one list, which
/// read as one block. A heading takes more above it than below.
fn gap(previous: Block, next: Block) -> &'static str {
    match (previous, next) {
        (Block::Item, Block::Item) => "<span font_size=\"3pt\">\n</span>",
        (_, Block::Heading) => "<span font_size=\"9pt\">\n</span>",
        _ => "<span font_size=\"6pt\">\n</span>",
    }
}

/// A heading's type: libadwaita's `title-1` to `title-4`, which a heading
/// wore as a class when it was a label of its own, as Pango sizes them
/// relative to the body (20, 15, 15, and 13 points over 11).
fn heading_type(level: HeadingLevel) -> (&'static str, u16) {
    match level {
        HeadingLevel::H1 => ("181%", 800),
        HeadingLevel::H2 => ("136%", 800),
        HeadingLevel::H3 => ("136%", 700),
        _ => ("118%", 700),
    }
}

/// One list of a document, its items counted before any of them is drawn:
/// an ordered list's numbers stand right-aligned on their periods and every
/// item's text at one place, the widest marker's end, which is a number
/// that only the list's last item says (`list_shapes`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ListShape {
    /// The first number, for an ordered list.
    pub start: Option<u64>,
    /// Its own items, not a nested list's.
    pub items: u64,
    /// Of them, those that begin with a task's box, which takes the
    /// number's or the bullet's place.
    pub tasks: u64,
}

impl ListShape {
    /// The numbers an ordered list's items are drawn with: a task's box
    /// takes no number.
    pub fn numbers(&self) -> Option<std::ops::Range<u64>> {
        let start = self.start?;
        Some(start..start.saturating_add(self.items.saturating_sub(self.tasks)))
    }

    /// Its widest number, which has the most digits of them: the last.
    pub fn widest(&self) -> Option<u64> {
        self.numbers()
            .and_then(|numbers| numbers.end.checked_sub(1).filter(|n| *n >= numbers.start))
    }
}

/// Every list in `events`, in the order the lists begin — a nested list
/// after the item it is in has begun — so a writer takes the next at each
/// `Tag::List`. One pass over events already parsed: no second parse.
pub(crate) fn list_shapes<'e, 'a: 'e>(
    events: impl IntoIterator<Item = &'e Event<'a>>,
) -> Vec<ListShape> {
    let mut shapes: Vec<ListShape> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    // An item has begun and nothing of it is written yet: a task marker
    // now is its box.
    let mut fresh = false;
    for event in events {
        match event {
            Event::Start(Tag::List(start)) => {
                open.push(shapes.len());
                shapes.push(ListShape {
                    start: *start,
                    ..ListShape::default()
                });
                fresh = false;
            }
            Event::Start(Tag::Item) => {
                if let Some(&list) = open.last() {
                    shapes[list].items += 1;
                }
                fresh = true;
            }
            // A loose list's item begins with a paragraph.
            Event::Start(Tag::Paragraph) => {}
            Event::TaskListMarker(_) => {
                if fresh {
                    if let Some(&list) = open.last() {
                        shapes[list].tasks += 1;
                    }
                }
                fresh = false;
            }
            Event::End(TagEnd::List(_)) => {
                open.pop();
                fresh = false;
            }
            _ => fresh = false,
        }
    }
    shapes
}

/// Figure spaces enough to stand `n` right-aligned under `widest`: a
/// figure space is a digit's width (U+2007), so with tabular figures every
/// number of the list ends at one place.
pub(crate) fn figure_pad(n: u64, widest: u64) -> String {
    let digits = |n: u64| n.checked_ilog10().unwrap_or(0) as usize + 1;
    "\u{2007}".repeat(digits(widest).saturating_sub(digits(n)))
}

/// A code block: monospace card with a copy button that confirms itself.
///
/// `reflow` is whether long lines may FOLD. A fenced code block may: at the
/// chat column's 320px minimum a line of code is wider than the pane, and
/// the alternative was a line cut off mid-glyph with a hairline overlay
/// scrollbar as the only sign there was more of it — a clipping bug's
/// silhouette, and it hid content in the one pane held to the highest bar.
/// A table may NOT: its columns ARE its meaning, and folding them makes
/// rubble of the grid, so a table keeps its horizontal scroller and gets an
/// honest one instead (see the caller).
/// A document's image, as a picture that fills in: the file is read
/// through the files service and decoded off the main thread, and the
/// widget takes the texture when it lands. Scaled down to the column,
/// never up; the alt text is the tooltip, and the whole caption when the
/// file cannot be read or is not an image.
pub(crate) fn picture(
    base: &DocumentBase,
    path: PathBuf,
    alt: &str,
    hold: Option<Hold>,
) -> gtk::Widget {
    picture_that(base, path, alt, hold, false)
}

thread_local! {
    /// Each picture's size when it was last decoded, by its file: one built
    /// again — its row scrolled back to — stands at its height from the
    /// start, rather than growing the row under the reader as it lands.
    static SIZES: RefCell<std::collections::HashMap<PathBuf, (i32, i32)>> = RefCell::default();
}

/// [`picture`], and whether a click `opens` its file: in a chat it is drawn
/// at a column's width, or half of one, which is no size to read a
/// screenshot at.
fn picture_that(
    base: &DocumentBase,
    path: PathBuf,
    alt: &str,
    hold: Option<Hold>,
    opens: bool,
) -> gtk::Widget {
    // The picture fills the column and scales down to it, never up: a
    // 1440px screenshot in a 600px column is the column wide and keeps
    // its aspect. Its minimum height is zero (it can shrink), so the
    // preview's viewport has to allocate natural heights, and does
    // (editor.rs, `preview_viewport`).
    let holder = gtk::Box::new(gtk::Orientation::Vertical, 4);
    holder.set_hexpand(true);
    let picture = gtk::Picture::builder()
        .content_fit(gtk::ContentFit::ScaleDown)
        .can_shrink(true)
        .hexpand(true)
        .halign(gtk::Align::Fill)
        .build();
    if let Some((width, height)) = SIZES.with(|sizes| sizes.borrow().get(&path).copied()) {
        picture.set_paintable(Some(&gtk::gdk::Paintable::new_empty(width, height)));
    }
    if !alt.is_empty() {
        // One that opens is named by its button.
        picture.set_tooltip_text((!opens).then_some(alt));
        picture.update_property(&[gtk::accessible::Property::Label(alt)]);
    }
    let shown: gtk::Widget = if opens {
        let name = path
            .strip_prefix(&base.root)
            .unwrap_or(&path)
            .display()
            .to_string();
        let button = gtk::Button::builder()
            .child(&picture)
            .tooltip_text(format!("Open {name}"))
            .css_classes(["flat", "markdown-picture"])
            .halign(gtk::Align::Start)
            .build();
        if !alt.is_empty() {
            button.update_property(&[gtk::accessible::Property::Label(&format!("Open {alt}"))]);
        }
        button.set_cursor_from_name(Some("pointer"));
        let open_file = base.open_file.clone();
        let opened = path.clone();
        button.connect_clicked(move |_| open_file(opened.clone(), None));
        button.upcast()
    } else {
        picture.clone().upcast()
    };
    holder.append(&shown);
    let name = path.strip_prefix(&base.root).unwrap_or(&path).to_path_buf();
    let files = base.files.clone();
    let alt = alt.to_string();
    let weak = holder.downgrade();
    let picture_weak = picture.downgrade();
    let shown_weak = shown.downgrade();
    glib::spawn_future_local(async move {
        // Outstanding until this task ends, whichever way it ends.
        let _hold = hold;
        let read_path = path.clone();
        let loaded = crate::runtime::runtime()
            .spawn_blocking(move || -> Result<gtk::gdk::Texture, String> {
                let bytes = files
                    .read(&read_path)
                    .map_err(|e| format!("could not be read: {e}"))?;
                crate::glycin::decode(&glib::Bytes::from_owned(bytes))
                    .map_err(|e| format!("is not an image this build can decode: {e}"))
            })
            .await;
        let (Some(holder), Some(picture)) = (weak.upgrade(), picture_weak.upgrade()) else {
            return;
        };
        let loaded = match loaded {
            Ok(inner) => inner,
            Err(e) => Err(format!("could not be decoded: {e}")),
        };
        match loaded {
            Ok(texture) => {
                tracing::debug!(
                    "markdown image {} loaded: {}x{}",
                    path.display(),
                    texture.width(),
                    texture.height()
                );
                SIZES.with(|sizes| {
                    sizes
                        .borrow_mut()
                        .insert(path.clone(), (texture.width(), texture.height()))
                });
                picture.set_paintable(Some(&texture));
            }
            Err(why) => {
                tracing::info!("markdown image {} {why}", path.display());
                SIZES.with(|sizes| sizes.borrow_mut().remove(&path));
                if let Some(shown) = shown_weak.upgrade() {
                    holder.remove(&shown);
                }
                holder.append(
                    &gtk::Label::builder()
                        .label(format!(
                            "[image: {}] — {} {why}",
                            if alt.is_empty() { "untitled" } else { &alt },
                            name.display()
                        ))
                        .css_classes(["dim-label"])
                        .wrap(true)
                        .wrap_mode(gtk::pango::WrapMode::WordChar)
                        .xalign(0.0)
                        .build(),
                );
            }
        }
    });
    holder.upcast()
}

/// Why a code block whose start was not kept is not copied.
const CUT_BLOCK: &str = "Not copied: this code block's start was not kept — the saved conversation outgrew its limit and its oldest part went";

/// A code block's card, its copy button copying `copies` — the whole block
/// — or refusing with the reason it cannot.
pub(crate) fn code_card(code: &str, copies: Result<String, String>, reflow: bool) -> gtk::Widget {
    let label = gtk::Label::builder()
        .label(code)
        .xalign(0.0)
        .selectable(true)
        .wrap(reflow)
        // Code has runs with no space to break at — a path, a long
        // identifier — so word wrapping alone would overflow the pane
        // rather than fold.
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .css_classes(["monospace"])
        .margin_top(10)
        .margin_bottom(10)
        .margin_start(10)
        .margin_end(10)
        .build();
    crate::doc_select::copies_across(&label);
    let scroller = gtk::ScrolledWindow::builder()
        .child(&label)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .hscrollbar_policy(if reflow {
            // Folded: there is nothing to the right, so a bar there could
            // only lie about it.
            gtk::PolicyType::Never
        } else {
            gtk::PolicyType::Automatic
        })
        .build();
    // And when there IS something to the right, the bar that says so takes
    // room of its own. An overlay scrollbar is a hairline that fades out
    // over a surface nobody has hovered — the right treatment for a long
    // document, and the wrong one for the single fact that a table
    // continues past the edge of a narrow pane.
    scroller.set_overlay_scrolling(reflow);
    let copy = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text(match &copies {
            Err(_) => "This code block's start was not kept, so it cannot be copied whole",
            Ok(whole) if whole != code => "Copy the whole code block, with the lines not shown",
            Ok(_) => "Copy code block",
        })
        .css_classes(["flat", "circular"])
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .margin_top(4)
        .margin_end(4)
        .build();
    // The button confirms itself; no toast needed this close by.
    crate::copy::button(&copy, copies);
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&scroller));
    overlay.add_overlay(&copy);
    let frame = gtk::Frame::builder().child(&overlay).build();
    frame.add_css_class("view");
    frame.upcast()
}

/// The most a picture in a table cell asks to be wide.
const PICTURE_IN_TABLE: i32 = 480;

/// Tables: a faithful monospace grid (native GtkGrid styling can come
/// later; alignment correctness comes first).
/// A table as a table: a grid of labels, the head row bold over a rule,
/// each column aligned as the markdown said, cells wrapping in place of
/// scrolling (David, 2026-09-22: "use a real table" — it was a monospace
/// grid in a code card). Each cell is Pango markup — its emphasis, its
/// strong text, its struck text, and its code in the code face
/// ([`cell_tag`], [`cell_code`]) — escaped as a paragraph's is.
///
/// Laid out by [`crate::table::Table`], not a `GtkGrid`: the grid measured
/// its height as though every column were a word wide, and a transcript row
/// kept the difference as a page of empty space.
///
/// Pictures stand in its cells, each by its cell's row and column: over
/// the cell's text, scaled down to the column's width, which the columns
/// share by what each wants (`crate::table::column_widths`).
pub(crate) fn table_card(
    alignments: &[pulldown_cmark::Alignment],
    rows: &[Vec<String>],
    mut pictures: Vec<((usize, usize), gtk::Widget)>,
) -> gtk::Widget {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0) as i32;
    let mut cells: Vec<Vec<gtk::Widget>> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let mut line = Vec::new();
        for column in 0..columns {
            let text = row.get(column as usize).map(String::as_str).unwrap_or("");
            let xalign = match alignments.get(column as usize) {
                Some(pulldown_cmark::Alignment::Center) => 0.5,
                Some(pulldown_cmark::Alignment::Right) => 1.0,
                _ => 0.0,
            };
            let classes = if index == 0 {
                vec!["markdown-table-cell", "markdown-table-head"]
            } else if index % 2 == 0 {
                vec!["markdown-table-cell", "markdown-table-alt"]
            } else {
                vec!["markdown-table-cell"]
            };
            let label = gtk::Label::builder()
                .label(text)
                .use_markup(true)
                .xalign(xalign)
                .yalign(0.0)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .max_width_chars(32)
                .selectable(true)
                .build();
            crate::doc_select::copies_across(&label);
            let here: Vec<gtk::Widget> = {
                let (here, rest) = std::mem::take(&mut pictures)
                    .into_iter()
                    .partition(|(cell, _)| *cell == (index, column as usize));
                pictures = rest;
                here.into_iter().map(|(_, picture)| picture).collect()
            };
            if here.is_empty() {
                for class in classes {
                    label.add_css_class(class);
                }
                line.push(label.upcast());
                continue;
            }
            // The cell's padding and stripe on the box that holds them.
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 6);
            for class in classes {
                cell.add_css_class(class);
            }
            // Wanting no more than a column's share: at its own width, a
            // screenshot's 1440px wanted all of the spare room, and the
            // column of words beside it wrapped a word a line.
            for picture in here {
                cell.append(&crate::steady::Steady::no_wider(&picture, PICTURE_IN_TABLE));
            }
            if !text.is_empty() {
                cell.append(&label);
            }
            line.push(cell.upcast());
        }
        cells.push(line);
    }
    let table = crate::table::Table::new(cells);
    table.add_css_class("markdown-table");
    // As wide as its columns, never stretched: its border and its striped
    // rows are the columns' own width, and a wide pane leaves the rest
    // empty beside it rather than inside it.
    table.set_halign(gtk::Align::Start);
    table.upcast()
}

/// The markup a table cell opens for an inline style: the same as a
/// paragraph's. Both renderers write cells with it, since both draw them
/// with [`table_card`].
pub(crate) fn cell_tag(tag: &pulldown_cmark::Tag) -> &'static str {
    match tag {
        pulldown_cmark::Tag::Emphasis => "<i>",
        pulldown_cmark::Tag::Strong => "<b>",
        pulldown_cmark::Tag::Strikethrough => "<s>",
        _ => "",
    }
}

/// [`cell_tag`]'s closing half.
pub(crate) fn cell_end_tag(tag: &pulldown_cmark::TagEnd) -> &'static str {
    match tag {
        pulldown_cmark::TagEnd::Emphasis => "</i>",
        pulldown_cmark::TagEnd::Strong => "</b>",
        pulldown_cmark::TagEnd::Strikethrough => "</s>",
        _ => "",
    }
}

/// A code span in a table cell: the code face, escaped.
pub(crate) fn cell_code(code: &str) -> String {
    format!("<tt>{}</tt>", glib::markup_escape_text(code))
}

/// Whether a link's address is one of its run's code spans, which a click
/// copies: their address is their own text ([`layout`]).
fn is_copy_span(spans: &[String], href: &str) -> bool {
    spans.iter().any(|span| span == href)
}

pub(crate) fn find_toast_overlay(widget: &gtk::Widget) -> Option<adw::ToastOverlay> {
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Ok(overlay) = current.clone().downcast::<adw::ToastOverlay>() {
            return Some(overlay);
        }
        child = current.first_child();
    }
    None
}

#[cfg(test)]
mod tests {
    /// A table cell keeps its strong, emphasised, and struck text and its
    /// code, escaped, as markup of its own; none of it leaks into the prose
    /// around the table, and a link in a cell keeps its words.
    #[test]
    fn a_cells_styles_are_the_cells() {
        let doc = "Before.\n\n| **Name** | Kind |\n|---|---|\n| *x* & ~~y~~ | `a<b` [docs](https://e.org) |\n\nAfter.\n";
        let items = super::layout(doc, None);
        let rows = items
            .iter()
            .find_map(|item| match item {
                super::Item::Table { rows, .. } => Some(rows.clone()),
                _ => None,
            })
            .expect("a table");
        assert_eq!(rows[0], vec!["<b>Name</b>", "Kind"]);
        assert_eq!(
            rows[1],
            vec!["<i>x</i> &amp; <s>y</s>", "<tt>a&lt;b</tt> docs"]
        );
        for item in &items {
            if let super::Item::Run { markup, .. } = item {
                for tag in ["<b>", "<i>", "<s>", "<a "] {
                    assert!(!markup.contains(tag), "{tag} leaked into {markup:?}");
                }
            }
        }
        for cell in rows.iter().flatten() {
            assert!(
                gtk::pango::parse_markup(cell, '\0').is_ok(),
                "{cell:?} is not markup"
            );
        }
    }

    /// A picture in a table is its cell's, and one that is no file of the
    /// checkout is its cell's words: neither stands above the table, over
    /// an empty row, nor leaks into the prose after it (2026-12-31).
    #[test]
    fn a_tables_pictures_are_its_cells() {
        let doc = "Before.\n\n| Before | After |\n|---|---|\n\
                   | ![Old](shots/a.png) | ![New](shots/b.png) and words |\n\
                   | ![Far](https://e.org/x.png) | |\n\nAfter.\n";
        let items = super::layout(doc, Some(&base()));
        let kinds: Vec<&str> = items
            .iter()
            .map(|item| match item {
                super::Item::Run { .. } => "run",
                super::Item::Table { .. } => "table",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["run", "table", "run"]);
        let super::Item::Table { rows, pictures, .. } = &items[1] else {
            panic!("a table");
        };
        let placed: Vec<_> = pictures
            .iter()
            .map(|p| (p.cell, p.path.to_str().unwrap(), p.alt.as_str()))
            .collect();
        assert_eq!(
            placed,
            [
                ((1, 0), "/checkout/docs/shots/a.png", "Old"),
                ((1, 1), "/checkout/docs/shots/b.png", "New"),
            ]
        );
        assert_eq!(rows[1], ["", " and words"]);
        assert_eq!(rows[2], ["<i>[image: Far]</i>", ""]);
        // With nowhere to read from, the words, in the cells.
        let items = super::layout(doc, None);
        let super::Item::Table { rows, pictures, .. } = &items[1] else {
            panic!("a table");
        };
        assert!(pictures.is_empty());
        assert_eq!(rows[1][0], "<i>[image: Old]</i>");
    }

    /// A picture of the checkout's inside a link keeps the link whole, and
    /// is its words.
    #[test]
    fn a_linked_picture_does_not_cut_its_link() {
        let items = super::layout("See [![Badge](b.png)](https://e.org) now.", Some(&base()));
        let [super::Item::Run { markup, .. }] = items.as_slice() else {
            panic!("one run: {items:?}");
        };
        assert!(gtk::pango::parse_markup(
            &markup
                .replace("<a href=\"https://e.org\">", "")
                .replace("</a>", ""),
            '\0'
        )
        .is_ok());
        assert!(markup.contains("[image: Badge]</i></a>"), "{markup}");
    }

    /// A table's picture is one widget through every row that streams in
    /// after it, not one read and decoded again for each.
    #[test]
    fn a_streaming_tables_pictures_are_kept() {
        crate::gtk_test::on_gtk_thread("table pictures: no display — skipped", || {
            fn drawn(widget: &gtk::Widget) -> Option<gtk::Widget> {
                if widget.is::<gtk::Picture>() {
                    return Some(widget.clone());
                }
                let mut child = widget.first_child();
                while let Some(current) = child {
                    if let Some(found) = drawn(&current) {
                        return Some(found);
                    }
                    child = current.next_sibling();
                }
                None
            }
            let doc = Incremental::new(Rc::new(|_: &str| {}), Some(base()));
            let head = "| a | b |\n|---|---|\n| ![x](x.png) | 1 |\n";
            doc.set_text(head);
            let first = drawn(doc.root.upcast_ref()).expect("a picture");
            doc.set_text(&format!("{head}| c | d |\n"));
            let second = drawn(doc.root.upcast_ref()).expect("a picture still");
            assert_eq!(first, second);
        });
    }

    /// A clipped answer's head that ends inside a code block copies the
    /// block whole; the blocks before it, already whole, copy themselves.
    #[test]
    fn a_clipped_code_block_copies_the_whole_block() {
        let lines: Vec<String> = (1..=12).map(|n| format!("line {n}")).collect();
        let whole = format!(
            "```sh\necho one\n```\nIntro.\n\n```text\n{}\n```\n",
            lines.join("\n")
        );
        let (head, hidden) = crate::chatdoc::clip_prose(&whole, 10, 10_000);
        assert!(hidden > 0, "the fixture is clipped: {head:?}");
        let mut items = super::layout(&head, None);
        super::with_whole_blocks(&mut items, &super::code_blocks(&whole));
        let codes: Vec<(String, Option<String>)> = items
            .into_iter()
            .filter_map(|item| match item {
                super::Item::Code { code, whole, .. } => Some((code, whole)),
                _ => None,
            })
            .collect();
        assert_eq!(codes[0], ("echo one".to_string(), None));
        assert_eq!(codes[1].0, lines[..4].join("\n"), "drawn: the head's part");
        assert_eq!(
            codes[1].1.as_deref(),
            Some(lines.join("\n").as_str()),
            "copied: the block whole"
        );
    }

    use super::*;

    fn base() -> DocumentBase {
        DocumentBase {
            files: taste_core::files::Files::Local,
            dir: PathBuf::from("/checkout/docs"),
            root: PathBuf::from("/checkout"),
            open_file: Rc::new(|_, _| {}),
        }
    }

    /// The labels a rendering set its prose in, in order, by their text.
    fn prose(widget: &gtk::Widget) -> Vec<String> {
        let mut found = Vec::new();
        let mut child = widget.first_child();
        while let Some(current) = child {
            match current.downcast_ref::<gtk::Label>() {
                // A code card's own label is monospace; prose is not.
                Some(label) if label.is_selectable() && !label.has_css_class("monospace") => {
                    found.push(label.text().to_string())
                }
                _ => found.extend(prose(&current)),
            }
            child = current.next_sibling();
        }
        found
    }

    /// A document streamed into [`Incremental`] a few characters at a
    /// time: a block, once another follows it, keeps its widget through
    /// every later update — nothing drawn is drawn again — and what is
    /// drawn at the end is what [`render_in`] draws of the whole text.
    #[test]
    fn a_streamed_document_keeps_what_it_has_drawn() {
        crate::gtk_test::on_gtk_thread("markdown streaming: no display — skipped", || {
            let text = "# Plan\n\nFirst we **read** the `config`.\n\n- one\n- two\n\n\
                        ```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n\
                        ---\n\nAnd a last paragraph, long enough to wrap in the column.";
            let doc = Incremental::new(Rc::new(|_: &str| {}), None);
            let children = |root: &gtk::Box| {
                let mut out = Vec::new();
                let mut child = root.first_child();
                while let Some(widget) = child {
                    child = widget.next_sibling();
                    out.push(widget);
                }
                out
            };
            let mut seen: Vec<gtk::Widget> = Vec::new();
            let bytes: Vec<usize> = (0..=text.len())
                .step_by(7)
                .chain(std::iter::once(text.len()))
                .filter(|at| text.is_char_boundary(*at))
                .collect();
            for at in bytes {
                doc.set_text(&text[..at]);
                let now = children(&doc.root);
                // Every block but the last one drawn before this update is
                // the same widget now.
                for (index, before) in seen.iter().enumerate().take(seen.len().saturating_sub(1)) {
                    assert_eq!(
                        now.get(index),
                        Some(before),
                        "block {index} was drawn again at byte {at}"
                    );
                }
                seen = now;
            }
            let whole = render_in(text, Rc::new(|_: &str| {}), None);
            let drawn = children(&doc.root);
            let rendered = children(whole.downcast_ref::<gtk::Box>().unwrap());
            assert_eq!(drawn.len(), rendered.len());
            for (a, b) in drawn.iter().zip(&rendered) {
                assert_eq!(a.type_(), b.type_());
            }
            assert_eq!(prose(doc.root.upcast_ref()), prose(&whole));
        });
    }

    /// What a streamed answer costs a frame: an answer of about 4 KB —
    /// paragraphs, a list, code — drawn as it grows, 40 bytes an update,
    /// the slowest update and the mean printed. `cargo test -p taste-app
    /// perf_streamed -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn perf_streamed_answer() {
        crate::gtk_test::on_gtk_thread("perf: no display — skipped", || {
            let mut text = String::new();
            for n in 0..20 {
                text.push_str(&format!(
                    "Paragraph {n} says something about the change, with **bold** and a \
                     `code span` in it, long enough to wrap twice in a column.\n\n- one \
                     point\n- another point\n\n```rust\nfn f{n}() -> u32 {{ {n} }}\n```\n\n"
                ));
            }
            let doc = Incremental::new(Rc::new(|_: &str| {}), None);
            let mut slowest = std::time::Duration::ZERO;
            let mut total = std::time::Duration::ZERO;
            let mut updates = 0u32;
            let mut at = 0;
            while at < text.len() {
                at = (at + 40).min(text.len());
                while !text.is_char_boundary(at) {
                    at += 1;
                }
                let started = std::time::Instant::now();
                doc.set_text(&text[..at]);
                let took = started.elapsed();
                slowest = slowest.max(took);
                total += took;
                updates += 1;
            }
            println!(
                "perf streamed answer: {} bytes in {updates} updates, mean {:.2} ms, slowest {:.2} ms",
                text.len(),
                total.as_secs_f64() * 1000.0 / f64::from(updates),
                slowest.as_secs_f64() * 1000.0
            );
        });
    }

    /// A heading, its paragraphs, and a list are ONE label, so a selection
    /// can run from the heading to the last bullet; a code block is a
    /// widget of its own and starts the next run.
    /// Code spans link to their own text, so the label's "Copy Link
    /// Address" copies the code — it copied `copy:0` — and a URL written as
    /// code links to the URL itself.
    /// Code in a link is the link's text, never a link of its own: a
    /// label cannot nest them, and one inside another drew the rest of the
    /// answer as one long link.
    #[test]
    fn code_in_a_link_is_not_a_second_link() {
        let items = layout(
            "Removed [`scripts/deploy-gcp`](scripts/deploy-gcp) and \
             [![shot](https://example.org/a.png)](https://example.org) today.\n\nNext.",
            None,
        );
        let Some(Item::Run { markup, spans, .. }) = items.first() else {
            panic!("a run: {items:?}");
        };
        assert_eq!(markup.matches("<a ").count(), 2, "{markup}");
        assert_eq!(markup.matches("</a>").count(), 2, "{markup}");
        assert!(
            markup.contains("<a href=\"scripts/deploy-gcp\"><tt>scripts/deploy-gcp</tt></a> and"),
            "{markup}"
        );
        assert!(spans.is_empty(), "{spans:?}");
        // Every link closed before the next opens.
        let mut open = 0;
        for piece in markup.split('<').skip(1) {
            if piece.starts_with("a ") {
                open += 1;
                assert_eq!(open, 1, "a link inside a link: {markup}");
            } else if piece.starts_with("/a>") {
                open -= 1;
            }
        }
        assert_eq!(open, 0, "{markup}");
    }

    #[test]
    fn a_code_span_links_to_what_it_says() {
        let items = layout("see `https://example.org/a?b=1` then `cargo test`", None);
        let Some(Item::Run { markup, spans, .. }) = items.first() else {
            panic!("a run: {items:?}");
        };
        assert!(
            markup.contains("<a href=\"https://example.org/a?b=1\""),
            "{markup}"
        );
        assert!(markup.contains("<a href=\"cargo test\""), "{markup}");
        assert!(!markup.contains("copy:"), "{markup}");
        assert_eq!(spans, &["cargo test".to_string()]);
        assert!(is_copy_span(spans, "cargo test"));
        assert!(!is_copy_span(spans, "https://example.org/a?b=1"));
    }

    /// Each list is counted as its own, in the order lists begin: a nested
    /// list's items are not its parent's, and a task's box takes no number.
    #[test]
    fn lists_are_counted_before_they_are_drawn() {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_TASKLISTS);
        let text = "8. a\n9. b\n10. c\n    1. x\n    2. y\n11. d\n\n\
                    - one\n- [ ] two\n- [x] three\n\n\
                    1. [ ] boxed\n2. numbered\n\n\
                    - loose\n\n- [ ] loose task\n";
        let events: Vec<Event> = Parser::new_ext(text, options).collect();
        let shape = |start, items, tasks| ListShape {
            start,
            items,
            tasks,
        };
        assert_eq!(
            list_shapes(&events),
            vec![
                shape(Some(8), 4, 0),
                shape(Some(1), 2, 0),
                shape(None, 3, 2),
                shape(Some(1), 2, 1),
                shape(None, 2, 1),
            ]
        );
        assert_eq!(shape(Some(8), 4, 0).widest(), Some(11));
        assert_eq!(shape(Some(1), 2, 1).numbers(), Some(1..2));
        assert_eq!(shape(Some(3), 0, 0).widest(), None);
        assert_eq!(shape(None, 3, 0).widest(), None);
    }

    /// What counting a document's lists costs the preview, which renders
    /// on each edit: the events collected rather than streamed, and the
    /// pass over them, beside the parse itself.
    #[test]
    #[ignore]
    fn perf_list_shapes() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        for name in [
            "build-aux/headless/fixtures/markdown-long.md",
            "build-aux/headless/fixtures/markdown-lists.md",
            "docs/ARCHITECTURE.md",
        ] {
            let text = std::fs::read_to_string(format!("{root}/{name}")).unwrap();
            let mut options = Options::empty();
            options.insert(Options::ENABLE_STRIKETHROUGH);
            options.insert(Options::ENABLE_TABLES);
            options.insert(Options::ENABLE_TASKLISTS);
            let rounds = 50;
            let started = std::time::Instant::now();
            let mut streamed = 0;
            for _ in 0..rounds {
                streamed += Parser::new_ext(&text, options).into_offset_iter().count();
            }
            let parse = started.elapsed() / rounds;
            let started = std::time::Instant::now();
            let mut lists = 0;
            for _ in 0..rounds {
                let events: Vec<_> = Parser::new_ext(&text, options).into_offset_iter().collect();
                lists += list_shapes(events.iter().map(|(event, _)| event)).len();
            }
            let counted = started.elapsed() / rounds;
            let events: Vec<_> = Parser::new_ext(&text, options).collect();
            let started = std::time::Instant::now();
            for _ in 0..rounds {
                std::hint::black_box(list_shapes(&events));
            }
            let pass = started.elapsed() / rounds;
            println!(
                "{name}: {} bytes, {} events, {} lists — parse streamed {parse:?}, \
                 collected and counted {counted:?}, the pass alone {pass:?}",
                text.len(),
                streamed / rounds as usize,
                lists / rounds as usize,
            );
        }
    }

    /// A number stands right-aligned under its list's widest: a figure
    /// space for each digit it has fewer of.
    #[test]
    fn a_number_is_padded_to_its_lists_widest() {
        assert_eq!(figure_pad(9, 12), "\u{2007}");
        assert_eq!(figure_pad(10, 12), "");
        assert_eq!(figure_pad(7, 100), "\u{2007}\u{2007}");
        assert_eq!(figure_pad(0, 9), "");
        assert_eq!(figure_pad(5, 5), "");
    }

    /// The chat's answer sets an ordered list's numbers in tabular figures,
    /// right-aligned on their periods.
    #[test]
    fn an_ordered_lists_numbers_are_right_aligned() {
        let items = layout("8. eight\n9. nine\n10. ten\n", None);
        let Some(Item::Run { markup, .. }) = items.first() else {
            panic!("a run: {items:?}");
        };
        assert!(
            markup.contains("<span font_features=\"tnum\">\u{2007}8.</span> eight"),
            "{markup}"
        );
        assert!(
            markup.contains("<span font_features=\"tnum\">10.</span> ten"),
            "{markup}"
        );
    }

    /// In the chat's own font, a figure space is as wide as a tabular
    /// digit, so a padded number ends where an unpadded one does: the
    /// label's periods stand in one column, and its text starts at one
    /// place on each item's first line.
    #[test]
    fn a_padded_number_ends_where_a_wider_one_does() {
        crate::gtk_test::on_gtk_thread("markdown lists: no display — skipped", || {
            let items = layout("8. eight\n9. nine\n10. ten\n11. eleven\n", None);
            let Some(Item::Run { markup, .. }) = items.first() else {
                panic!("a run: {items:?}");
            };
            let label = gtk::Label::new(None);
            label.set_markup(markup);
            let layout = label.layout();
            let text = layout.text().to_string();
            let x_of = |needle: &str| {
                let index = text.find(needle).expect(needle) as i32;
                let place = layout.index_to_pos(index);
                f64::from(place.x()) / f64::from(gtk::pango::SCALE)
            };
            let periods: Vec<f64> = [". eight", ". nine", ". ten", ". eleven"]
                .iter()
                .map(|period| x_of(period))
                .collect();
            let texts: Vec<f64> = ["eight", "nine", "ten", "eleven"]
                .iter()
                .map(|word| x_of(word))
                .collect();
            println!("chat list: periods at {periods:?}, text at {texts:?}");
            for column in [&periods, &texts] {
                for x in column {
                    assert!((x - column[2]).abs() < 0.5, "{periods:?} {texts:?}");
                }
            }
        });
    }

    #[test]
    fn prose_runs_are_one_label_so_a_selection_can_cross_them() {
        crate::gtk_test::on_gtk_thread("markdown runs: no display — skipped", || {
            let rendered = render(
                "# Title\n\nFirst paragraph.\n\n- one\n- two\n  - nested\n\nAfter the list.\n\n\
                 ```\ncode\n```\n\nAfter the code.",
                Rc::new(|_: &str| {}),
            );
            let runs = prose(&rendered);
            assert_eq!(runs.len(), 2, "{runs:?}");
            let first = &runs[0];
            for part in [
                "Title",
                "First paragraph.",
                "• one",
                "• two",
                "• nested",
                "After the list.",
            ] {
                assert!(first.contains(part), "{part} missing from {first:?}");
            }
            assert!(!first.contains("code"), "{first:?}");
            assert_eq!(runs[1], "After the code.");
        });
    }

    /// A long document is several runs, each a section or so: a label
    /// draws itself whole for each change of its selection.
    #[test]
    fn a_long_document_is_runs_of_bounded_length() {
        crate::gtk_test::on_gtk_thread("markdown runs: no display — skipped", || {
            let paragraph = "Words in a paragraph that goes on for a while. ".repeat(12);
            let mut doc = String::new();
            for section in 0..20 {
                doc.push_str(&format!("## Section {section}\n\n"));
                for _ in 0..4 {
                    doc.push_str(&paragraph);
                    doc.push_str("\n\n");
                }
            }
            let runs = prose(&render(&doc, Rc::new(|_: &str| {})));
            assert!(runs.len() > 5, "{} runs", runs.len());
            for run in &runs {
                assert!(run.len() < RUN_MOST + 2 * paragraph.len(), "{}", run.len());
            }
            // A short one with headings among it is still one.
            let short = prose(&render(
                "## One\n\nA line.\n\n## Two\n\nAnother.",
                Rc::new(|_: &str| {}),
            ));
            assert_eq!(short.len(), 1, "{short:?}");
        });
    }

    #[test]
    fn a_path_link_names_a_file_and_maybe_a_line_and_a_url_does_not() {
        use taste_core::anchor::Anchor;
        assert_eq!(
            base().resolve_link("../crates/taste-app/src/filetree.rs#L4136"),
            Some((
                PathBuf::from("/checkout/crates/taste-app/src/filetree.rs"),
                Some(Anchor::Line(4136))
            ))
        );
        assert_eq!(
            base().resolve_link("ENVIRONMENTS.md:20"),
            Some((
                PathBuf::from("/checkout/docs/ENVIRONMENTS.md"),
                Some(Anchor::Line(20))
            ))
        );
        assert_eq!(
            base().resolve_link("talk/slides.pdf#page=3"),
            Some((
                PathBuf::from("/checkout/docs/talk/slides.pdf"),
                Some(Anchor::Page(3))
            ))
        );
        assert_eq!(
            base().resolve_link("/README.md"),
            Some((PathBuf::from("/checkout/README.md"), None))
        );
        assert_eq!(base().resolve_link("https://example.org/a.md"), None);
        assert_eq!(base().resolve_link("#heading"), None);
        assert_eq!(base().resolve_link("../../etc/passwd"), None);
    }

    /// The decode the preview relies on, glycin's, against a real
    /// screenshot of the docs set: a PNG the size of the window comes back
    /// as a texture of that size, off any thread.
    #[test]
    fn a_docs_screenshot_decodes_to_a_texture() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/screenshots/hero.png");
        let bytes = std::fs::read(&path).expect("the docs set has a hero shot");
        let texture = crate::glycin::tests::decode_here(&glib::Bytes::from_owned(bytes))
            .expect("a PNG decodes");
        assert_eq!((texture.width(), texture.height()), (1440, 900));
    }

    #[test]
    fn a_relative_source_resolves_beside_the_document_and_never_above_the_root() {
        assert_eq!(
            base().resolve("screenshots/hero.png"),
            Some(PathBuf::from("/checkout/docs/screenshots/hero.png"))
        );
        assert_eq!(
            base().resolve("../README%20art.png?raw=1"),
            Some(PathBuf::from("/checkout/README art.png"))
        );
        assert_eq!(
            base().resolve("/assets/logo.svg"),
            Some(PathBuf::from("/checkout/assets/logo.svg"))
        );
        // An absolute path in the checkout, as an agent names a file it
        // just wrote, is that file.
        assert_eq!(
            base().resolve("/checkout/target/shots/start-3.png"),
            Some(PathBuf::from("/checkout/target/shots/start-3.png"))
        );
        assert_eq!(base().resolve("../../etc/passwd"), None);
        assert_eq!(base().resolve("https://example.org/a.png"), None);
        assert_eq!(base().resolve("data:image/png;base64,AAAA"), None);
    }
}
