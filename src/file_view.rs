//! One file of the diff, as two halves: the old side goes in the window's left column and
//! the new side in the right one, each a clickable header and a body.
//!
//! Each side is a GtkSourceView holding the *whole* file, so syntax highlighting and line
//! numbers are correct. Unchanged regions are hidden with an invisible tag. Like meld, the
//! sides aren't padded to line up: each column scrolls on its own, kept in sync through the
//! layout's anchors, and the curved links between them are drawn by the window.

use crate::comment_card::{Action, Card, Target};
use crate::comments::{self, Comment, Location, Reply, Side as CommentSide, Thread};
use crate::diff::{self, Block, ChunkKind, Gap, Layout, Note};
use crate::git::{Content, FileChange, Staging, staging_of};
use crate::lsp;
use gtk::prelude::*;
use gtk::{cairo, gdk, gio, glib, graphene};
use sourceview5::prelude::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};

const GAP_HEIGHT: i32 = 24;
/// Space between a comment card and the text around it, and the side of its pane.
const CARD_MARGIN: i32 = 6;
const COMMENT_COLOR: (f64, f64, f64) = (0.96, 0.69, 0.13);
const RESOLVED_COLOR: (f64, f64, f64) = (0.55, 0.55, 0.55);

pub fn kind_color(kind: ChunkKind) -> (f64, f64, f64) {
    match kind {
        ChunkKind::Insert => (0.20, 0.72, 0.30),
        ChunkKind::Delete => (0.90, 0.27, 0.27),
        ChunkKind::Replace => (0.26, 0.52, 0.96),
    }
}

fn rgba((r, g, b): (f64, f64, f64), a: f64) -> gdk::RGBA {
    gdk::RGBA::new(r as f32, g as f32, b as f32, a as f32)
}

pub struct Side {
    pub view: sourceview5::View,
    pub buffer: sourceview5::Buffer,
    /// Scrolls horizontally; vertically, the whole column scrolls.
    pub scroller: gtk::ScrolledWindow,
    pub hidden: gtk::TextTag,
    /// Marks the current search match.
    pub current: gtk::TextTag,
    pads: RefCell<Vec<gtk::TextTag>>,
}

impl Side {
    fn new(text: &str, path: &str, scheme: Option<&sourceview5::StyleScheme>) -> Side {
        let buffer = sourceview5::Buffer::new(None);
        buffer.set_enable_undo(false);
        buffer.set_highlight_matching_brackets(false);
        buffer.set_style_scheme(scheme);
        // The buffer would show a trailing newline as an extra empty line.
        let text = text.strip_suffix('\n').unwrap_or(text);
        buffer.set_text(text);
        if !crate::syntax::highlight(&buffer, text, path)
            && let Some(lang) =
                sourceview5::LanguageManager::default().guess_language(Some(path), None)
        {
            buffer.set_language(Some(&lang));
        }

        let view = sourceview5::View::with_buffer(&buffer);
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_monospace(true);
        view.set_highlight_current_line(false);
        view.set_left_margin(6);
        view.set_right_margin(12);
        // Render tabs as narrow as the surrounding code style (2 spaces) instead of the
        // default 8, which blows out the side-by-side diff columns.
        view.set_tab_width(2);
        // GtkSourceView puts "Change Case" items in the built-in menu, which still opens
        // from the keyboard; they make no sense on read-only text.
        view.set_extra_menu(None::<&gio::MenuModel>);
        view.add_css_class("diff-text");

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            // Below the text rather than over it, where it would cover the last gap band
            // and clicks meant for the scrollbar would reveal its lines.
            .overlay_scrolling(false)
            .hexpand(true)
            .child(&view)
            .build();

        let hidden = gtk::TextTag::builder().invisible(true).build();
        buffer.tag_table().add(&hidden);
        add_line_numbers(&view, &buffer, &hidden);
        let current = gtk::TextTag::builder()
            .background_rgba(&gdk::RGBA::new(1.0, 0.55, 0.0, 0.85))
            .foreground_rgba(&gdk::RGBA::BLACK)
            .build();
        buffer.tag_table().add(&current);
        Side {
            view,
            buffer,
            scroller,
            hidden,
            current,
            pads: RefCell::default(),
        }
    }

    fn line_iter(&self, line: usize) -> gtk::TextIter {
        self.buffer
            .iter_at_line(line as i32)
            .unwrap_or_else(|| self.buffer.end_iter())
    }

    fn tag_lines(&self, tag: &gtk::TextTag, lines: std::ops::Range<usize>) {
        self.buffer.apply_tag(
            tag,
            &self.line_iter(lines.start),
            &self.line_iter(lines.end),
        );
    }

    fn tag_chars(&self, tag: &gtk::TextTag, base: i32, chars: std::ops::Range<usize>) {
        let start = self.buffer.iter_at_offset(base + chars.start as i32);
        let end = self.buffer.iter_at_offset(base + chars.end as i32);
        self.buffer.apply_tag(tag, &start, &end);
    }

    fn apply_layout(&self, layout: &diff::SideLayout) {
        let (start, end) = self.buffer.bounds();
        self.buffer.remove_tag(&self.hidden, &start, &end);
        let table = self.buffer.tag_table();
        for tag in self.pads.take() {
            table.remove(&tag);
        }
        let line_count = self.buffer.line_count() as usize;
        for range in &layout.hidden {
            let mut start = self.line_iter(range.start);
            // When hiding up to the end, also hide the preceding newline: otherwise the last
            // (newline-less) line still takes up a row.
            if range.end >= line_count && range.start > 0 {
                start.backward_char();
            }
            self.buffer
                .apply_tag(&self.hidden, &start, &self.line_iter(range.end));
        }
        let mut pads = self.pads.borrow_mut();
        for (&line, &px) in &layout.pad_above {
            if line as i32 >= self.buffer.line_count() {
                continue;
            }
            let tag = gtk::TextTag::builder().pixels_above_lines(px).build();
            table.add(&tag);
            self.tag_lines(&tag, line..line + 1);
            pads.push(tag);
        }
    }
}

/// Line height used for files that haven't been built yet, until a real one is measured.
const ESTIMATED_LINE_HEIGHT: i32 = 18;

/// A search hit: side (0 = old, 1 = new), line, and char columns within the line.
pub struct Hit {
    pub side: usize,
    pub line: usize,
    pub cols: std::ops::Range<usize>,
}

/// Called with the path of the file whose index state changed in place.
pub type OnStaged = Box<dyn Fn(&str)>;

/// State shared by all file views of a window.
pub struct Shared {
    /// Measured height of a text line, 0 until the first view is realized.
    pub line_height: Cell<i32>,
    pub scheme: RefCell<Option<sourceview5::StyleScheme>>,
    pub search_settings: sourceview5::SearchSettings,
    /// Called when the first measured line height differs from what layouts were made with.
    pub on_line_height: RefCell<Option<Box<dyn Fn()>>>,
    /// Called after a file's layout changes.
    pub on_relayout: RefCell<Option<Box<dyn Fn()>>>,
    /// Reloads the comparison, after the index changes.
    pub on_reload: RefCell<Option<Box<dyn Fn()>>>,
    /// Called with a path when that file's index state changed in place (stage or unstage
    /// of one of its changes), for the sidebar alone.
    pub on_staged: RefCell<Option<OnStaged>>,
    /// Repository root, as comments are keyed by it.
    pub root: RefCell<String>,
    /// Author of comments written in this window.
    pub author: String,
    /// Language servers for the window's repository.
    pub lsp: std::sync::Arc<lsp::Manager>,
    /// Called with a path and 0-based line to reveal a definition in the diff.
    pub on_goto: RefCell<Option<Box<dyn Fn(&str, usize)>>>,
    /// Whether a path is one of the files shown, so that it can be jumped to.
    pub has_file: RefCell<Option<Box<dyn Fn(&str) -> bool>>>,
}

/// What a file shows in one column: a header and the body below it.
struct Half {
    widget: gtk::Box,
    body: gtk::Overlay,
    placeholder: gtk::Box,
    decorations: gtk::DrawingArea,
    /// Folds the whole file down to its header.
    fold: gtk::Image,
    toggle_label: gtk::Label,
    comment_count: gtk::Label,
    /// The status badge, restyled in place as staging changes.
    status: gtk::Label,
    /// Width the cards were last measured for.
    width: Cell<i32>,
}

impl Half {
    fn new(change: &FileChange, side: usize, stat: usize, message: Option<&str>) -> Half {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.add_css_class("file-section");

        let header_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let fold = gtk::Image::from_icon_name("pan-down-symbolic");
        fold.set_tooltip_text(Some("Hide file"));
        header_box.append(&fold);
        let status = gtk::Label::new(Some(&change.status.to_string()));
        style_status(&status, change.status, change.staging);
        header_box.append(&status);
        let title = match (&change.old_path, side) {
            (Some(old), 0) => old,
            _ => &change.path,
        };
        let path = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .build();
        path.add_css_class("file-path");
        header_box.append(&path);
        if stat > 0 {
            let (text, class) = match side {
                0 => (format!("−{stat}"), "stat-del"),
                _ => (format!("+{stat}"), "stat-add"),
            };
            let l = gtk::Label::new(Some(&text));
            l.add_css_class(class);
            header_box.append(&l);
        }
        let comment_count = gtk::Label::new(None);
        comment_count.add_css_class("comment-count");
        comment_count.set_visible(false);
        header_box.append(&comment_count);
        let toggle_label = gtk::Label::new(None);
        toggle_label.add_css_class("dim-label");
        toggle_label.add_css_class("caption");
        header_box.append(&toggle_label);
        let header = gtk::Button::builder()
            .child(&header_box)
            .cursor(&gdk::Cursor::from_name("pointer", None).unwrap())
            .build();
        header.add_css_class("file-header");
        widget.append(&header);

        let body = gtk::Overlay::new();
        let placeholder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        match message {
            None => body.set_child(Some(&placeholder)),
            Some(msg) => {
                toggle_label.set_visible(false);
                let l = gtk::Label::new(Some(msg));
                l.add_css_class("dim-label");
                l.add_css_class("placeholder");
                body.set_child(Some(&l));
            }
        }
        widget.append(&body);
        let decorations = gtk::DrawingArea::new();
        decorations.set_can_target(false);
        body.add_overlay(&decorations);
        Half {
            widget,
            body,
            placeholder,
            decorations,
            fold,
            toggle_label,
            comment_count,
            status,
            width: Cell::new(0),
        }
    }

    fn header(&self) -> gtk::Button {
        self.widget.first_child().and_downcast().unwrap()
    }

    /// Restyles the status badge in place, after staging changed.
    fn set_state(&self, status: char, staging: Option<Staging>) {
        self.status.set_label(&status.to_string());
        style_status(&self.status, status, staging);
    }
}

/// Everything about one `FileView` that staging can change after its construction.
struct Volatile {
    /// The file in the index, rewritten by every stage and unstage.
    index: Option<Content>,
    /// git status letter. Only the staging of an untracked file can change it.
    status: char,
    /// How much of the change is staged, when the new side is the working tree.
    staging: Option<Staging>,
    /// Changed lines on each side whose change is staged: on the old side, lines the index
    /// no longer has; on the new side, the ones it already has.
    staged: [Vec<std::ops::Range<usize>>; 2],
}

pub struct FileView {
    halves: [Half; 2],
    pub change: FileChange,
    /// The parts of `change` that staging rewrites in place. The window reads the two
    /// latter fields through `staging_state`.
    vol: RefCell<Volatile>,
    shared: Rc<Shared>,
    /// Sanitized old/new text; `None` for binary files and files without content changes.
    texts: Option<[String; 2]>,
    /// The text views are expensive, so they're only built once the file scrolls into view.
    sides: OnceCell<[Side; 2]>,
    search_contexts: OnceCell<[sourceview5::SearchContext; 2]>,
    blocks: Vec<Block>,
    collapsed: Cell<bool>,
    /// Only the header is shown.
    folded: Cell<bool>,
    /// Hidden unchanged lines (on the old side) shown anyway, while collapsed.
    revealed: RefCell<Vec<std::ops::Range<usize>>>,
    /// The region (on the old side) the text's context menu offers to hide again.
    menu_region: RefCell<Option<std::ops::Range<usize>>>,
    /// The change the text's context menu offers to stage (true) or unstage (false).
    menu_stage: RefCell<Option<(bool, diff::Chunk)>>,
    /// The symbol the text's context menu is about: side, 0-based line and UTF-16 column,
    /// and where to point the card.
    menu_symbol: RefCell<Option<(usize, u32, u32, f64, f64)>>,
    /// The definition or type card, while one is open.
    lsp_popover: RefCell<Option<gtk::Popover>>,
    /// Guards against a slow answer from an earlier lookup replacing a newer one.
    lsp_seq: Cell<u64>,
    pub layout: RefCell<Layout>,
    /// Comment cards (including one being written) and where their lines are.
    cards: RefCell<Vec<(Card, Location)>>,
    on_toggle: RefCell<Option<Box<dyn Fn()>>>,
    weak_self: Weak<FileView>,
}

impl FileView {
    pub fn new(change: FileChange, shared: Rc<Shared>, collapsed: bool) -> Rc<FileView> {
        let old_text = diff::sanitize(change.old.text());
        let new_text = diff::sanitize(change.new.text());
        let is_text = change.old.is_text() && change.new.is_text();
        let blocks = if is_text {
            diff::diff_lines(&old_text, &new_text)
        } else {
            Vec::new()
        };
        let has_changes = blocks.iter().any(|b| matches!(b, Block::Change(_)));

        let (added, removed) = blocks.iter().fold((0, 0), |(a, r), b| match b {
            Block::Change(c) => (a + c.new.len(), r + c.old.len()),
            _ => (a, r),
        });
        let staged = match &change.index {
            Some(index) if is_text && has_changes && index.is_text() => {
                diff::staged_lines(&blocks, &old_text, &diff::sanitize(index.text()), &new_text)
            }
            _ => Default::default(),
        };
        let vol = Volatile {
            index: change.index.clone(),
            status: change.status,
            staging: change.staging,
            staged,
        };
        let texts = (is_text && has_changes).then_some([old_text, new_text]);
        let message = match (&change.old, &change.new) {
            _ if texts.is_some() => None,
            (Content::Binary, _) | (_, Content::Binary) => Some("Binary file"),
            (Content::TooLarge, _) | (_, Content::TooLarge) => Some("File too large to display"),
            _ if change.old_path.is_some() => Some("Renamed without content changes"),
            _ => Some("No content changes"),
        };
        let halves = [
            Half::new(&change, 0, removed, message),
            Half::new(&change, 1, added, message),
        ];

        let this = Rc::new_cyclic(|weak_self| FileView {
            halves,
            change,
            vol: RefCell::new(vol),
            shared,
            texts,
            sides: OnceCell::new(),
            search_contexts: OnceCell::new(),
            blocks,
            collapsed: Cell::new(collapsed),
            folded: Cell::new(false),
            revealed: RefCell::default(),
            menu_region: RefCell::default(),
            menu_stage: RefCell::default(),
            menu_symbol: RefCell::default(),
            lsp_popover: RefCell::default(),
            lsp_seq: Cell::default(),
            layout: RefCell::default(),
            cards: RefCell::default(),
            on_toggle: RefCell::default(),
            weak_self: weak_self.clone(),
        });
        for (side, half) in this.halves.iter().enumerate() {
            let weak = Rc::downgrade(&this);
            half.decorations.connect_resize(move |_, width, _| {
                let Some(this) = weak.upgrade() else { return };
                let changed = this.halves[side].width.replace(width) != width;
                if changed && !this.cards.borrow().is_empty() {
                    // Cards wrap differently now; not during allocation, though.
                    let weak = this.weak_self.clone();
                    glib::idle_add_local_once(move || {
                        if let Some(this) = weak.upgrade() {
                            this.relayout();
                        }
                    });
                }
            });
            let weak = Rc::downgrade(&this);
            half.body.connect_get_child_position(move |_, child| {
                weak.upgrade().and_then(|this| this.card_rect(side, child))
            });
            // Claimed here so the header button around it doesn't see the click.
            let click = gtk::GestureClick::new();
            let weak = Rc::downgrade(&this);
            click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Some(this) = weak.upgrade() {
                    this.set_folded(!this.folded.get());
                }
            });
            half.fold.add_controller(click);
            if this.texts.is_some() {
                this.setup_gap_input(side);
            }
            let weak = Rc::downgrade(&this);
            half.header().connect_clicked(move |_| {
                let Some(this) = weak.upgrade() else { return };
                if this.folded.get() {
                    this.set_folded(false);
                } else if this.halves[0].toggle_label.is_visible() {
                    // Only while there is something to toggle.
                    this.set_collapsed(!this.collapsed.get());
                }
            });
        }
        if this.texts.is_some() {
            this.update_toggle_label();
            this.relayout();
        }
        this
    }

    /// The file's part of the left (0) or right (1) column.
    pub fn section(&self, side: usize) -> &gtk::Box {
        &self.halves[side].widget
    }

    /// Old and new side, if the text views have been built.
    pub fn sides(&self) -> Option<&[Side; 2]> {
        self.sides.get()
    }

    /// Creates the text views, replacing the placeholder.
    pub fn ensure_built(&self) {
        let Some([old_text, new_text]) = &self.texts else {
            return;
        };
        if self.sides.get().is_some() {
            return;
        }
        let scheme = self.shared.scheme.borrow().clone();
        let path = &self.change.path;
        let sides = [
            Side::new(old_text, path, scheme.as_ref()),
            Side::new(new_text, path, scheme.as_ref()),
        ];
        self.apply_change_tags(&sides);
        let settings = &self.shared.search_settings;
        let _ = self.search_contexts.set(sides.each_ref().map(|s| {
            let ctx = sourceview5::SearchContext::new(&s.buffer, Some(settings));
            ctx.set_highlight(true);
            // The context raises its highlight tag to the top when it finishes scanning;
            // keep the current-match tag above it.
            let (current, table) = (s.current.clone(), s.buffer.tag_table());
            ctx.connect_occurrences_count_notify(move |_| current.set_priority(table.size() - 1));
            ctx
        }));

        // The line height is only known once a view has its font, i.e. once it's realized.
        let weak = self.weak_self.clone();
        sides[0].view.connect_realize(move |view| {
            let Some(this) = weak.upgrade() else { return };
            let (_, h) = view.create_pango_layout(Some("Ag|")).size();
            let measured = (h + 512) >> 10; // PANGO_PIXELS, as GtkTextLayout does
            if measured != this.shared.line_height.replace(measured)
                && let Some(f) = &*this.shared.on_line_height.borrow()
            {
                f();
            }
            this.relayout();
        });
        for (i, (side, half)) in sides.iter().zip(&self.halves).enumerate() {
            let weak = self.weak_self.clone();
            half.decorations.set_draw_func(move |_, cr, w, h| {
                if let Some(this) = weak.upgrade() {
                    this.draw_decorations(i, cr, w, h);
                }
            });
            self.setup_comment_input(i, side);
            self.setup_staged_tooltip(i, side);
        }
        let _ = self.sides.set(sides);
        self.relayout();
        for (side, half) in self.sides().unwrap().iter().zip(&self.halves) {
            half.body.set_child(Some(&side.scroller));
        }
    }

    /// Whether there are texts to show in full or as changes only (not binary, say).
    pub fn has_texts(&self) -> bool {
        self.texts.is_some()
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed.get()
    }

    /// The status letter and staging, as stage and unstage may have changed them.
    pub fn staging_state(&self) -> (char, Option<Staging>) {
        let v = self.vol.borrow();
        (v.status, v.staging)
    }

    pub fn set_collapsed(&self, collapsed: bool) {
        if self.texts.is_none() || self.collapsed.get() == collapsed {
            return;
        }
        self.collapsed.set(collapsed);
        if collapsed {
            self.revealed.borrow_mut().clear();
        }
        self.update_toggle_label();
        self.relayout();
        if let Some(f) = &*self.on_toggle.borrow() {
            f();
        }
    }

    pub fn is_folded(&self) -> bool {
        self.folded.get()
    }

    /// Hides or shows everything but the header, on both sides.
    pub fn set_folded(&self, folded: bool) {
        if self.folded.replace(folded) == folded {
            return;
        }
        for half in &self.halves {
            half.body.set_visible(!folded);
            half.fold.set_icon_name(Some(if folded {
                "pan-end-symbolic"
            } else {
                "pan-down-symbolic"
            }));
            half.fold
                .set_tooltip_text(Some(if folded { "Show file" } else { "Hide file" }));
            half.toggle_label.set_visible(false);
        }
        // Puts the toggle label back, if there's something to toggle.
        self.relayout();
        if let Some(f) = &*self.on_toggle.borrow() {
            f();
        }
        if let Some(f) = &*self.shared.on_relayout.borrow() {
            f();
        }
    }

    /// Shows these hidden lines (on the old side).
    fn reveal(&self, lines: std::ops::Range<usize>) {
        self.revealed.borrow_mut().push(lines);
        self.relayout();
    }

    /// Hides again the revealed lines of a region.
    fn unreveal(&self, region: &std::ops::Range<usize>) {
        let revealed = diff::subtract(&self.revealed.borrow(), region);
        *self.revealed.borrow_mut() = revealed;
        self.relayout();
    }

    /// The gap band at `y` in one side's body.
    fn gap_at(&self, side: usize, y: f64) -> Option<Gap> {
        self.sides()?;
        let layout = self.layout.borrow();
        let y = y.floor() as i32;
        let gap = layout
            .gaps
            .iter()
            .find(|g| (g.y[side]..g.y[side] + g.height).contains(&y));
        gap.cloned()
    }

    /// Clicking a gap band shows its lines; right-clicking it offers to show only some of
    /// them. Revealed lines are hidden again from the text's context menu.
    fn setup_gap_input(&self, side: usize) {
        let body = &self.halves[side].body;
        let click = gtk::GestureClick::builder().button(0).build();
        // Before the text view under the band sees it.
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.weak_self.clone();
        click.connect_pressed(move |gesture, n, x, y| {
            let Some(this) = weak.upgrade() else { return };
            let Some(gap) = this.gap_at(side, y) else {
                return;
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            match gesture.current_button() {
                gdk::BUTTON_SECONDARY => this.show_gap_menu(side, &gap, x, y),
                gdk::BUTTON_PRIMARY if n == 1 => this.reveal(gap.region),
                _ => {}
            }
        });
        body.add_controller(click);

        let motion = gtk::EventControllerMotion::new();
        let weak = self.weak_self.clone();
        let update_cursor = move |y: Option<f64>| {
            let Some(this) = weak.upgrade() else { return };
            let Some(sides) = this.sides() else { return };
            let over = y.is_some_and(|y| this.gap_at(side, y).is_some());
            sides[side]
                .view
                .set_cursor_from_name(Some(if over { "pointer" } else { "text" }));
        };
        let update = update_cursor.clone();
        motion.connect_motion(move |_, _, y| update(Some(y)));
        motion.connect_leave(move |_| update_cursor(None));
        body.add_controller(motion);
    }

    fn show_gap_menu(&self, side: usize, gap: &Gap, x: f64, y: f64) {
        let body = &self.halves[side].body;
        let group = gio::SimpleActionGroup::new();
        let menu = gio::Menu::new();
        let shows = gio::Menu::new();
        let add = |menu: &gio::Menu, label: &str, f: Box<dyn Fn(&FileView)>| {
            let name = format!("a{}", group.list_actions().len());
            let action = gio::SimpleAction::new(&name, None);
            let weak = self.weak_self.clone();
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade() {
                    f(&this);
                }
            });
            group.add_action(&action);
            menu.append(Some(label), Some(&format!("gap.{name}")));
        };
        let lines = gap.lines.clone();
        let n = lines.len();
        let all = lines.clone();
        add(
            &shows,
            &format!("Show All {n} Line{}", if n == 1 { "" } else { "s" }),
            Box::new(move |t| t.reveal(all.clone())),
        );
        for k in [10, 50] {
            // Unless what would be left is too short to stay hidden.
            if n > k + diff::MIN_HIDDEN {
                let (s, e) = (lines.start, lines.end);
                add(
                    &shows,
                    &format!("Show First {k} Lines"),
                    Box::new(move |t| t.reveal(s..s + k)),
                );
                add(
                    &shows,
                    &format!("Show Last {k} Lines"),
                    Box::new(move |t| t.reveal(e - k..e)),
                );
            }
        }
        menu.append_section(None, &shows);
        if lines != gap.region {
            let hides = gio::Menu::new();
            let region = gap.region.clone();
            add(
                &hides,
                &format!("Hide {} Unchanged Lines", region.len()),
                Box::new(move |t| t.unreveal(&region)),
            );
            menu.append_section(None, &hides);
        }

        body.insert_action_group("gap", Some(&group));
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_cursor_from_name(Some("pointer"));
        popover.set_parent(body);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|popover| {
            // Not right away: the chosen item is activated after the menu closes.
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
        popover.popup();
    }

    fn update_toggle_label(&self) {
        let collapsed = self.collapsed.get();
        for half in &self.halves {
            half.toggle_label.set_label(if collapsed {
                "Show full file"
            } else {
                "Show changes only"
            });
        }
    }

    /// Called after the file is switched between "changes only" and "full file".
    pub fn connect_toggle(&self, f: impl Fn() + 'static) {
        *self.on_toggle.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_style_scheme(&self, scheme: Option<&sourceview5::StyleScheme>) {
        for side in self.sides().into_iter().flatten() {
            side.buffer.set_style_scheme(scheme);
            crate::syntax::recolor(&side.buffer);
        }
    }

    /// Case-insensitive search through the visible lines of both sides. Works on the raw
    /// text, so it doesn't need the views to be built.
    pub fn find(&self, needle: &str) -> Vec<Hit> {
        let Some(texts) = self.texts.as_ref().filter(|_| !self.folded.get()) else {
            return Vec::new();
        };
        let needle: Vec<char> = needle.chars().map(fold_case).collect();
        let layout = self.layout.borrow();
        let mut hits = Vec::new();
        for (side, text) in texts.iter().enumerate() {
            let hidden = &layout.sides[side].hidden;
            let mut ranges = hidden.iter().peekable();
            for (line, content) in text.split('\n').enumerate() {
                while ranges.next_if(|r| r.end <= line).is_some() {}
                if ranges.peek().is_some_and(|r| r.contains(&line)) {
                    continue;
                }
                let chars: Vec<char> = content.chars().map(fold_case).collect();
                let mut col = 0;
                while col + needle.len() <= chars.len() {
                    if chars[col..col + needle.len()] == needle[..] {
                        hits.push(Hit {
                            side,
                            line,
                            cols: col..col + needle.len(),
                        });
                        col += needle.len();
                    } else {
                        col += 1;
                    }
                }
            }
        }
        hits
    }

    /// y of the top of one side's body (where line y = 0 is) in `target`'s coordinates;
    /// `None` while folded.
    pub fn body_y(&self, side: usize, target: &impl IsA<gtk::Widget>) -> Option<f64> {
        if self.folded.get() {
            return None;
        }
        self.halves[side]
            .body
            .compute_point(target, &graphene::Point::zero())
            .map(|p| p.y() as f64)
    }

    fn apply_change_tags(&self, [old, new]: &[Side; 2]) {
        let tags = |side: &Side| {
            let table = side.buffer.tag_table();
            let mk = |kind, line_alpha, inline_alpha| {
                let line = gtk::TextTag::builder()
                    .paragraph_background_rgba(&rgba(kind_color(kind), line_alpha))
                    .build();
                let inline = gtk::TextTag::builder()
                    .background_rgba(&rgba(kind_color(kind), inline_alpha))
                    .build();
                table.add(&line);
                table.add(&inline);
                (line, inline)
            };
            [
                mk(ChunkKind::Insert, 0.16, 0.0),
                mk(ChunkKind::Delete, 0.16, 0.0),
                mk(ChunkKind::Replace, 0.14, 0.32),
            ]
        };
        let (old_tags, new_tags) = (tags(old), tags(new));
        let idx = |k| match k {
            ChunkKind::Insert => 0,
            ChunkKind::Delete => 1,
            ChunkKind::Replace => 2,
        };
        for block in &self.blocks {
            let Block::Change(c) = block else { continue };
            let i = idx(c.kind);
            old.tag_lines(&old_tags[i].0, c.old.clone());
            new.tag_lines(&new_tags[i].0, c.new.clone());
            if c.kind != ChunkKind::Replace {
                continue;
            }
            let (os, oe) = (old.line_iter(c.old.start), old.line_iter(c.old.end));
            let (ns, ne) = (new.line_iter(c.new.start), new.line_iter(c.new.end));
            let otext = old.buffer.text(&os, &oe, true);
            let ntext = new.buffer.text(&ns, &ne, true);
            if let Some((oranges, nranges)) = diff::diff_inline(&otext, &ntext) {
                for r in oranges {
                    old.tag_chars(&old_tags[i].1, os.offset(), r);
                }
                for r in nranges {
                    new.tag_chars(&new_tags[i].1, ns.offset(), r);
                }
            }
        }
    }

    /// Recomputes which lines are hidden and how they're padded.
    pub fn relayout(&self) {
        if self.texts.is_none() {
            return;
        }
        let lh = match self.shared.line_height.get() {
            0 => ESTIMATED_LINE_HEIGHT,
            lh => lh,
        };
        let notes = self.notes();
        let layout = diff::layout(
            &self.blocks,
            &notes,
            self.collapsed.get(),
            &self.revealed.borrow(),
            lh,
            GAP_HEIGHT,
        );
        // Whether showing only the changes hides anything; if not, there's nothing to toggle.
        let can_hide = if self.collapsed.get() {
            !layout.gaps.is_empty() || !layout.revealed.is_empty()
        } else {
            !diff::layout(&self.blocks, &notes, true, &[], lh, GAP_HEIGHT)
                .gaps
                .is_empty()
        };
        for half in &self.halves {
            half.toggle_label
                .set_visible(can_hide && !self.folded.get());
            half.header().set_tooltip_text(
                can_hide.then_some("Toggle between changes only and the full file"),
            );
        }
        for ((card, _), y) in self.cards.borrow().iter().zip(&layout.notes) {
            card.widget.set_visible(y.is_some());
        }
        for (side, half) in self.halves.iter().enumerate() {
            half.body.queue_allocate();
            // Also makes room for a gap band below the last visible line.
            let height = layout.height[side];
            match self.sides() {
                Some(sides) => {
                    sides[side].apply_layout(&layout.sides[side]);
                    sides[side].scroller.set_height_request(height);
                    half.decorations.queue_draw();
                }
                None => half.placeholder.set_height_request(height),
            }
        }
        *self.layout.borrow_mut() = layout;
        if let Some(f) = &*self.shared.on_relayout.borrow() {
            f();
        }
    }

    fn root(&self) -> String {
        self.shared.root.borrow().clone()
    }

    /// Re-reads this file's comments from the database.
    pub fn reload_comments(&self) {
        let root = self.root();
        match comments::store().and_then(|s| s.threads(&root, Some(&self.change.path))) {
            Ok(list) => self.set_comments(list),
            Err(e) => eprintln!("twain: {e}"),
        }
    }

    /// Shows these comments, keeping any that are being edited as they are.
    pub fn set_comments(&self, list: Vec<Thread>) {
        for (side, half) in self.halves.iter().enumerate() {
            let n = list
                .iter()
                .filter(|t| t.comment.side.index() == side)
                .count();
            half.comment_count
                .set_label(&format!("{n} comment{}", if n == 1 { "" } else { "s" }));
            half.comment_count.set_visible(n > 0);
        }
        let mut cards = self.cards.borrow_mut();
        let mut kept = Vec::new();
        for (card, loc) in cards.drain(..) {
            if card.editor.is_some() {
                kept.push((card, loc));
            } else {
                self.remove_card_widget(&card);
            }
        }
        drop(cards);
        if let Some(texts) = &self.texts {
            let blobs = texts.each_ref().map(|t| comments::blob_oid(t));
            let root = std::path::PathBuf::from(self.root());
            let mut hunks: Option<Vec<comments::Hunk>> = None;
            for Thread { comment, replies } in list {
                if kept.iter().any(|(c, _)| c.comment.id == comment.id) {
                    continue;
                }
                let side = comment.side.index();
                let wanted = match &comment.commit {
                    Some(commit) if comment.wants_hunks(&blobs[side]) => Some(commit),
                    _ => None,
                };
                let hunks = match wanted {
                    // Fetched once for every comment of the file, from whichever commit the
                    // first one was written at: a later one is verified against its lines.
                    Some(commit) => hunks
                        .get_or_insert_with(|| {
                            crate::git::hunks_since(&root, commit, &self.change.path)
                        })
                        .as_slice(),
                    None => &[],
                };
                let loc = comment.locate(&texts[side], &blobs[side], hunks);
                let outdated = loc.outdated;
                kept.push((self.make_card(comment, replies, outdated, None), loc));
            }
        } else {
            for (card, _) in &kept {
                self.remove_card_widget(card);
            }
            kept.clear();
        }
        kept.sort_by_key(|(c, loc)| {
            (
                c.comment.side,
                loc.lines.start,
                c.comment.id.is_empty(),
                c.comment.created,
            )
        });
        *self.cards.borrow_mut() = kept;
        self.relayout();
    }

    fn make_card(
        &self,
        comment: Comment,
        replies: Vec<Reply>,
        outdated: bool,
        editing: Option<Target>,
    ) -> Card {
        let (weak, id) = (self.weak_self.clone(), comment.id.clone());
        let act = Rc::new(move |action| {
            if let Some(this) = weak.upgrade() {
                this.on_card_action(&id, action);
            }
        });
        let side = comment.side.index();
        let card = Card::new(comment, replies, outdated, editing, act);
        self.halves[side].body.add_overlay(&card.widget);
        card
    }

    fn remove_card_widget(&self, card: &Card) {
        self.halves[card.comment.side.index()]
            .body
            .remove_overlay(&card.widget);
    }

    fn focus_editor(&self, id: &str) {
        let editor = self
            .cards
            .borrow()
            .iter()
            .find(|(c, _)| c.comment.id == id)
            .and_then(|(c, _)| c.editor.clone());
        if let Some(editor) = editor {
            // Once it has been allocated.
            glib::idle_add_local_once(move || {
                editor.grab_focus();
            });
        }
    }

    /// Replaces a card with a fresh one, with an editor for `editing` or none.
    fn replace_card(&self, id: &str, editing: Option<Target>) {
        let mut cards = self.cards.borrow_mut();
        let Some(i) = cards.iter().position(|(c, _)| c.comment.id == id) else {
            return;
        };
        let (old, loc) = cards.remove(i);
        self.remove_card_widget(&old);
        let card = self.make_card(old.comment, old.replies, loc.outdated, editing);
        cards.insert(i, (card, loc));
        drop(cards);
        self.relayout();
    }

    fn remove_card(&self, id: &str) {
        let mut cards = self.cards.borrow_mut();
        let Some(i) = cards.iter().position(|(c, _)| c.comment.id == id) else {
            return;
        };
        let (old, _) = cards.remove(i);
        self.remove_card_widget(&old);
        drop(cards);
        self.relayout();
    }

    fn on_card_action(&self, id: &str, action: Action) {
        let thread = self
            .cards
            .borrow()
            .iter()
            .find(|(c, _)| c.comment.id == id)
            .map(|(c, _)| (c.comment.clone(), c.replies.clone()));
        let Some((mut comment, replies)) = thread else {
            return;
        };
        if matches!(action, Action::Save(..) | Action::Cancel)
            && let Some(sides) = self.sides()
        {
            // Rather than wherever focus would go once the editor is gone.
            sides[comment.side.index()].view.grab_focus();
        }
        let reply = |rid: &str| replies.iter().find(|r| r.id == rid).cloned();
        let root = self.root();
        let result = match action {
            Action::Resize => {
                self.relayout();
                return;
            }
            Action::Edit(target) => {
                self.replace_card(id, Some(target));
                self.focus_editor(id);
                return;
            }
            Action::Cancel => {
                if id.is_empty() {
                    self.remove_card(id);
                } else {
                    self.replace_card(id, None);
                }
                return;
            }
            Action::Save(_, text) if text.is_empty() => return,
            Action::Save(Target::Comment, text) => {
                comment.body = text;
                comment.updated = comments::now();
                // Stop editing, so that the reload below shows the saved version.
                self.remove_card(id);
                comments::store().and_then(|s| s.put(&root, &mut [comment]))
            }
            Action::Save(Target::Reply(rid), text) => {
                let mut r = if rid.is_empty() {
                    Reply::new(&comment, &text, &self.shared.author)
                } else {
                    let Some(r) = reply(&rid) else { return };
                    r
                };
                r.body = text;
                r.updated = comments::now();
                self.remove_card(id);
                comments::store().and_then(|s| s.put_replies(&root, &mut [r]))
            }
            Action::Delete(Target::Comment) => {
                comments::store().and_then(|s| s.delete(&root, &[comment]).map(drop))
            }
            Action::Delete(Target::Reply(rid)) => {
                let Some(r) = reply(&rid) else { return };
                comments::store().and_then(|s| s.delete_replies(&root, &[r]))
            }
            Action::ToggleResolved => {
                comment.resolved = !comment.resolved;
                comment.updated = comments::now();
                comments::store().and_then(|s| s.put(&root, &mut [comment]))
            }
        };
        if let Err(e) = result {
            eprintln!("twain: {e}");
        }
        self.reload_comments();
    }

    /// Opens an editor for a new comment on the selected lines (or the cursor's line).
    fn comment_on_selection(&self, side: usize) {
        let (Some(sides), Some(texts)) = (self.sides(), &self.texts) else {
            return;
        };
        let buffer = &sides[side].buffer;
        let (a, b) = buffer.selection_bounds().unwrap_or_else(|| {
            let i = buffer.iter_at_mark(&buffer.get_insert());
            (i, i)
        });
        let start = a.line() as usize;
        let mut end = b.line() as usize;
        if end > start && b.starts_line() {
            end -= 1;
        }
        // Only one new comment at a time.
        self.remove_card("");
        let mut comment = Comment::new(
            &self.change.path,
            CommentSide::from_index(side),
            start..end + 1,
            "",
            &self.shared.author,
            &texts[side],
        );
        comment.commit = crate::git::head_commit(std::path::Path::new(&self.root()));
        let loc = Location {
            lines: start..end + 1,
            outdated: false,
            changed: false,
        };
        let card = self.make_card(comment, Vec::new(), false, Some(Target::Comment));
        self.cards.borrow_mut().push((card, loc));
        self.relayout();
        self.focus_editor("");
    }

    fn setup_comment_input(&self, i: usize, side: &Side) {
        let group = gio::SimpleActionGroup::new();
        let action = gio::SimpleAction::new("comment", None);
        let weak = self.weak_self.clone();
        action.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade() {
                this.comment_on_selection(i);
            }
        });
        group.add_action(&action);
        let action = gio::SimpleAction::new("hide-unchanged", None);
        let weak = self.weak_self.clone();
        action.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade()
                && let Some(region) = this.menu_region.take()
            {
                this.unreveal(&region);
            }
        });
        group.add_action(&action);
        let action = gio::SimpleAction::new("stage", None);
        let weak = self.weak_self.clone();
        action.connect_activate(move |_, _| {
            if let Some(this) = weak.upgrade()
                && let Some((stage, chunk)) = this.menu_stage.take()
            {
                this.stage(stage, &chunk);
            }
        });
        group.add_action(&action);
        for (name, what) in [
            ("definition", lsp::Lookup::Definition),
            ("type", lsp::Lookup::Hover),
        ] {
            let action = gio::SimpleAction::new(name, None);
            let weak = self.weak_self.clone();
            action.connect_activate(move |_, _| {
                if let Some(this) = weak.upgrade()
                    && let Some((side, line, col, x, y)) = this.menu_symbol.take()
                {
                    this.lookup_symbol(side, line, col, (x, y), what);
                }
            });
            group.add_action(&action);
        }
        side.view.insert_action_group("side", Some(&group));

        let keys = gtk::EventControllerKey::new();
        let pending_g = Rc::new(Cell::new(false));
        let weak = self.weak_self.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let plain = !mods.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK,
            );
            if plain
                && matches!(key, gdk::Key::c | gdk::Key::C)
                && let Some(this) = weak.upgrade()
            {
                this.comment_on_selection(i);
                return glib::Propagation::Stop;
            }
            // `gd`, Vim style. The pause keeps a `g` typed much earlier from turning a later
            // `d` into a definition lookup.
            if plain && matches!(key, gdk::Key::g | gdk::Key::G) {
                pending_g.set(true);
                let pending = pending_g.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                    pending.set(false)
                });
                return glib::Propagation::Stop;
            }
            let what =
                if plain && matches!(key, gdk::Key::d | gdk::Key::D) && pending_g.replace(false) {
                    Some(lsp::Lookup::Definition)
                } else if plain && matches!(key, gdk::Key::k | gdk::Key::K) {
                    Some(lsp::Lookup::Hover)
                } else {
                    pending_g.set(false);
                    None
                };
            if let Some(what) = what
                && let Some(this) = weak.upgrade()
            {
                if let Some((line, col, at)) = this.symbol_here(i) {
                    this.lookup_symbol(i, line, col, at, what);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        side.view.add_controller(keys);

        // Ctrl+click, like editors: show the definition of the symbol under the pointer.
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_PRIMARY)
            .build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = self.weak_self.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            if !gesture
                .current_event_state()
                .contains(gdk::ModifierType::CONTROL_MASK)
            {
                return;
            }
            let Some(this) = weak.upgrade() else { return };
            let Some(sides) = this.sides() else { return };
            let view = &sides[i].view;
            let (bx, by) =
                view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            let Some(iter) = view.iter_at_location(bx, by) else {
                return;
            };
            let ch = iter.char();
            if ch == '\0' || ch.is_whitespace() {
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            view.buffer().place_cursor(&iter);
            let text = line_text(&view.buffer(), iter.line());
            let col = utf16_col(&text, iter.line_offset() as usize);
            this.lookup_symbol(i, iter.line() as u32, col, (x, y), lsp::Lookup::Definition);
        });
        side.view.add_controller(click);

        // Right clicks get our own menu in place of the built-in one, whose editing entries
        // are of no use here. A right click outside the selection comments on the clicked
        // line. On a revealed unchanged line, the menu also offers to hide its region again.
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let view = side.view.downgrade();
        let weak = self.weak_self.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let (Some(view), Some(this)) = (view.upgrade(), weak.upgrade()) else {
                return;
            };
            // Always keep the built-in menu from opening: without a claim it does even here,
            // with its editing entries, when parts of a line without text are clicked.
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let (bx, by) =
                view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            let Some(iter) = view.iter_at_location(bx, by) else {
                return;
            };
            let buffer = view.buffer();
            let inside = buffer
                .selection_bounds()
                .is_some_and(|(a, b)| a.line() <= iter.line() && iter.line() <= b.line());
            if !inside {
                buffer.place_cursor(&iter);
            }
            // A selection was made on purpose, so ask about its start; otherwise about the
            // clicked position itself.
            let symbol = buffer
                .selection_bounds()
                .filter(|(a, b)| a.line() <= iter.line() && iter.line() <= b.line())
                .map(|(a, _)| a)
                .unwrap_or(iter);
            let symbol_text = line_text(&buffer, symbol.line());
            *this.menu_symbol.borrow_mut() = Some((
                i,
                symbol.line() as u32,
                utf16_col(&symbol_text, symbol.line_offset() as usize),
                x,
                y,
            ));
            let menu = gio::Menu::new();
            let section = gio::Menu::new();
            section.append(Some("Copy"), Some("clipboard.copy"));
            section.append(Some("Select All"), Some("selection.select-all"));
            menu.append_section(None, &section);
            let section = gio::Menu::new();
            section.append(Some("Add Comment (C)"), Some("side.comment"));
            let line = iter.line() as usize;
            let layout = this.layout.borrow();
            let region = layout.revealed.iter().find(|r| r[i].contains(&line));
            if let Some(region) = region {
                let n = region[i].len();
                let label = format!("Hide {n} Unchanged Line{}", if n == 1 { "" } else { "s" });
                section.append(Some(&label), Some("side.hide-unchanged"));
            }
            menu.append_section(None, &section);
            *this.menu_region.borrow_mut() = region.map(|r| r[0].clone());

            let section = gio::Menu::new();
            section.append(
                Some("Show Definition (gd or Ctrl+click)"),
                Some("side.definition"),
            );
            section.append(Some("Show Type (K)"), Some("side.type"));
            menu.append_section(None, &section);

            let chunk = this.can_stage().then(|| {
                this.blocks.iter().find_map(|b| match b {
                    Block::Change(c) if [&c.old, &c.new][i].contains(&line) => Some(c.clone()),
                    _ => None,
                })
            });
            let stage = chunk.flatten().map(|c| {
                let staged = this.vol.borrow().staged[i]
                    .iter()
                    .any(|r| r.contains(&line));
                (!staged, c)
            });
            if let Some((stage, _)) = &stage {
                let section = gio::Menu::new();
                let label = if *stage {
                    "Stage Change"
                } else {
                    "Unstage Change"
                };
                section.append(Some(label), Some("side.stage"));
                menu.append_section(None, &section);
            }
            *this.menu_stage.borrow_mut() = stage;

            let popover = gtk::PopoverMenu::from_model(Some(&menu));
            popover.set_cursor_from_name(Some("pointer"));
            popover.set_parent(&view);
            popover.set_has_arrow(false);
            popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            // Parents are meant to present their popovers on every allocation, so they grow
            // with their contents; layout managers do, but the text view only presents its
            // own. Without this the menu keeps the size it first measured and scrolls.
            popover.add_tick_callback(|popover, _| {
                popover.present();
                glib::ControlFlow::Continue
            });
            popover.connect_closed(|popover| {
                // Not right away: the chosen item is activated after the menu closes.
                let popover = popover.clone();
                glib::idle_add_local_once(move || popover.unparent());
            });
            popover.popup();
        });
        side.view.add_controller(click);
    }

    /// The selected symbol, or the one under the cursor, on one side: its LSP position and
    /// where to point a card about it.
    fn symbol_here(&self, side: usize) -> Option<(u32, u32, (f64, f64))> {
        let sides = self.sides()?;
        let buffer = &sides[side].buffer;
        let iter = buffer
            .selection_bounds()
            .map(|(start, _)| start)
            .unwrap_or_else(|| buffer.iter_at_mark(&buffer.get_insert()));
        let text = line_text(buffer, iter.line());
        let col = utf16_col(&text, iter.line_offset() as usize);
        let rect = sides[side].view.iter_location(&iter);
        let (x, y) = sides[side].view.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            rect.x(),
            rect.y(),
        );
        Some((iter.line() as u32, col, (x as f64, y as f64)))
    }

    /// Asks the language server about a symbol and shows the answer in a card by it.
    fn lookup_symbol(&self, side: usize, line: u32, col: u32, at: (f64, f64), what: lsp::Lookup) {
        let Some(texts) = self.texts.as_ref() else {
            return;
        };
        let (path, text) = match side {
            0 => (
                self.change.old_path.as_deref().unwrap_or(&self.change.path),
                &texts[0],
            ),
            _ => (self.change.path.as_str(), &texts[1]),
        };
        if text.is_empty() {
            return;
        }
        let seq = self.lsp_seq.get() + 1;
        self.lsp_seq.set(seq);
        self.open_lsp(side, at);
        self.fill_lsp(|card| card.append(&message_label("Looking up…")));
        let (lsp, path, text) = (self.shared.lsp.clone(), path.to_string(), text.clone());
        let weak = self.weak_self.clone();
        glib::spawn_future_local(async move {
            let answer =
                gio::spawn_blocking(move || lsp.lookup(&path, &text, line, col, what)).await;
            let Some(this) = weak.upgrade() else { return };
            // A newer lookup may have been started while this one waited.
            if this.lsp_seq.get() == seq {
                this.populate_lsp(answer);
            }
        });
    }

    /// A fresh card pointed at the symbol; the caller fills it.
    fn open_lsp(&self, side: usize, at: (f64, f64)) {
        self.close_lsp();
        let Some(sides) = self.sides() else { return };
        let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        card.add_css_class("lsp-card");
        card.set_size_request(420, -1);
        let popover = gtk::Popover::new();
        popover.set_child(Some(&card));
        popover.set_parent(&sides[side].view);
        popover.set_has_arrow(true);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(at.0 as i32, at.1 as i32, 1, 1)));
        popover.connect_closed(|popover| {
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
        popover.popup();
        *self.lsp_popover.borrow_mut() = Some(popover);
    }

    fn close_lsp(&self) {
        if let Some(popover) = self.lsp_popover.borrow_mut().take() {
            popover.popdown();
            if popover.parent().is_some() {
                popover.unparent();
            }
        }
    }

    fn fill_lsp(&self, fill: impl FnOnce(&gtk::Box)) {
        let Some(popover) = self.lsp_popover.borrow().clone() else {
            return;
        };
        let Some(card) = popover.child().and_downcast::<gtk::Box>() else {
            return;
        };
        while let Some(child) = card.first_child() {
            card.remove(&child);
        }
        fill(&card);
        popover.present();
    }

    fn populate_lsp<E>(&self, answer: Result<Result<lsp::Answer, String>, E>) {
        let goto = |path: &str| {
            self.shared
                .has_file
                .borrow()
                .as_ref()
                .is_some_and(|f| f(path))
        };
        match answer {
            Ok(Ok(lsp::Answer::Definition(locations))) => self.fill_lsp(|card| {
                let title = match locations.len() {
                    0 => "No definition found".to_string(),
                    1 => "Definition".to_string(),
                    n => format!("{n} definitions"),
                };
                card.append(&caption(&title));
                for location in locations.iter().take(3) {
                    let path = gtk::Label::builder()
                        .label(format!("{}:{}", location.path, location.line + 1))
                        .xalign(0.0)
                        .max_width_chars(60)
                        .ellipsize(gtk::pango::EllipsizeMode::Middle)
                        .build();
                    path.add_css_class("lsp-path");
                    card.append(&path);
                    let in_diff = goto(&location.path);
                    if let Some(snippet) = &location.snippet {
                        let code = gtk::Label::builder()
                            .label(if in_diff {
                                first_lines(snippet, 8)
                            } else {
                                snippet.clone()
                            })
                            .xalign(0.0)
                            .max_width_chars(72)
                            .wrap(true)
                            .wrap_mode(gtk::pango::WrapMode::Char)
                            .selectable(true)
                            .build();
                        if in_diff {
                            code.add_css_class("lsp-source");
                            card.append(&code);
                        } else {
                            // Somewhere else on the machine: show a taller peek, since
                            // there's nowhere in this diff to go.
                            let scroller = gtk::ScrolledWindow::builder()
                                .hscrollbar_policy(gtk::PolicyType::Never)
                                .vscrollbar_policy(gtk::PolicyType::Automatic)
                                .propagate_natural_height(true)
                                .max_content_height(240)
                                .child(&code)
                                .build();
                            scroller.add_css_class("lsp-source");
                            card.append(&scroller);
                        }
                    }
                    if in_diff {
                        let button = gtk::Button::with_label("Show in Diff");
                        button.add_css_class("pill");
                        button.set_halign(gtk::Align::End);
                        button.set_cursor_from_name(Some("pointer"));
                        let weak = self.weak_self.clone();
                        let (path, line) = (location.path.clone(), location.line);
                        button.connect_clicked(move |_| {
                            if let Some(this) = weak.upgrade() {
                                if let Some(go) = &*this.shared.on_goto.borrow() {
                                    go(&path, line);
                                }
                                this.close_lsp();
                            }
                        });
                        card.append(&button);
                    } else {
                        let button = gtk::Button::with_label("Copy Path");
                        button.add_css_class("pill");
                        button.set_halign(gtk::Align::End);
                        button.set_cursor_from_name(Some("pointer"));
                        let location = format!("{}:{}", location.path, location.line + 1);
                        let clipboard = card.clipboard();
                        button.connect_clicked(move |_| clipboard.set_text(&location));
                        card.append(&button);
                    }
                }
                let more = locations.len().saturating_sub(3);
                if more > 0 {
                    card.append(&caption(&format!("and {more} more")));
                }
            }),
            Ok(Ok(lsp::Answer::Hover(text))) => self.fill_lsp(move |card| {
                card.append(&caption("Type"));
                card.append(&message_label(&text));
            }),
            Ok(Err(err)) => self.fill_lsp(move |card| card.append(&message_label(&err))),
            Err(_) => self.fill_lsp(|card| card.append(&message_label("internal error"))),
        }
    }

    /// Whether changes can be staged and unstaged here: the new side is the working tree, and
    /// the text is all there is (not lossily decoded, not a rename).
    pub fn can_stage(&self) -> bool {
        let c = &self.change;
        let intact = |content: &Content| match content {
            Content::Text(t) => !t.contains('\u{FFFD}'),
            Content::Missing => true,
            _ => false,
        };
        self.texts.is_some()
            && c.old_path.is_none()
            && self.vol.borrow().index.as_ref().is_some_and(intact)
            && intact(&c.old)
            && intact(&c.new)
    }

    /// Stages (copies to the index from the working tree) or unstages (copies from the old
    /// side) the parts of a change that aren't already so, then updates this file's state in
    /// place and its sidebar row, without reloading anything else. F5 still comes back here.
    fn stage(&self, stage: bool, chunk: &diff::Chunk) {
        let c = &self.change;
        let Some(index) = self.vol.borrow().index.clone() else {
            return;
        };
        let (target, range) = match stage {
            true => (&c.new, &chunk.new),
            false => (&c.old, &chunk.old),
        };
        self.set_index(target, diff::revise(index.text(), target.text(), range));
    }

    /// Stages or unstages the whole file at once, like [`Self::stage`] does one change.
    pub fn stage_all(&self, stage: bool) {
        if !self.can_stage() {
            return;
        }
        let c = &self.change;
        let target = if stage { &c.new } else { &c.old };
        self.set_index(target, target.text().to_string());
    }

    /// Writes `text`, revised towards `target`, as this file's index entry.
    fn set_index(&self, target: &Content, text: String) {
        let c = &self.change;
        // A file that's entirely gone from the index rather than empty in it.
        let removed = text.is_empty() && matches!(target, Content::Missing);
        let root = std::path::PathBuf::from(&*self.shared.root.borrow());
        if let Err(err) = crate::git::set_index(&root, &c.path, (!removed).then_some(&text)) {
            return eprintln!("twain: could not update the index for {}: {err}", c.path);
        }

        // The texts didn't change and the index content is the one `revise` just wrote, so
        // everything the ui shows of the staging follows without touching the repository.
        let index = if removed {
            Content::Missing
        } else {
            Content::Text(text.clone())
        };
        let mut v = self.vol.borrow_mut();
        v.index = Some(index.clone());
        // An entry vanishing from the index makes an added file untracked again; staging
        // one makes an untracked file tracked.
        match (v.status, removed) {
            ('A', true) => v.status = '?',
            ('?', false) => v.status = 'A',
            _ => {}
        }
        v.staging = v
            .staging
            .is_some()
            .then(|| staging_of(&c.old, &index, &c.new));
        v.staged = match (&v.index, &self.texts) {
            (Some(idx), Some([old_text, new_text])) if idx.is_text() => {
                diff::staged_lines(&self.blocks, old_text, &diff::sanitize(&text), new_text)
            }
            _ => Default::default(),
        };
        let (status, staging) = (v.status, v.staging);
        drop(v);
        for half in &self.halves {
            half.set_state(status, staging);
            half.decorations.queue_draw();
        }
        if let Some(f) = &*self.shared.on_staged.borrow() {
            f(&c.path);
        }
    }

    /// Says "Staged" over the hatched lines.
    fn setup_staged_tooltip(&self, i: usize, side: &Side) {
        side.view.set_has_tooltip(true);
        let weak = self.weak_self.clone();
        side.view
            .connect_query_tooltip(move |view, x, y, keyboard, tooltip| {
                let Some(this) = weak.upgrade() else {
                    return false;
                };
                if keyboard {
                    return false;
                }
                let (_, by) = view.window_to_buffer_coords(gtk::TextWindowType::Widget, x, y);
                let (iter, _) = view.line_at_y(by);
                let line = iter.line() as usize;
                if !this.vol.borrow().staged[i]
                    .iter()
                    .any(|r| r.contains(&line))
                {
                    return false;
                }
                // Not over the space above the line, where comment cards and gap bands go.
                let layout = this.layout.borrow();
                let top = layout.line_y(i, line);
                if by < top || by >= top + layout.line_height() {
                    return false;
                }
                tooltip.set_text(Some("Staged"));
                true
            });
    }

    fn side_width(&self, side: usize) -> i32 {
        match self.halves[side].body.width() {
            0 => 600,
            w => w,
        }
    }

    /// Space each card needs, measured at the width of its side.
    fn notes(&self) -> Vec<Note> {
        self.cards
            .borrow()
            .iter()
            .map(|(card, loc)| {
                let side = card.comment.side.index();
                let width = self.side_width(side) - 2 * CARD_MARGIN;
                Note {
                    side,
                    lines: loc.lines.clone(),
                    height: card.height_for(width) + 2 * CARD_MARGIN,
                }
            })
            .collect()
    }

    /// Where a card goes in its side's body overlay.
    fn card_rect(&self, side: usize, child: &gtk::Widget) -> Option<gdk::Rectangle> {
        let cards = self.cards.borrow();
        let layout = self.layout.borrow();
        let i = cards
            .iter()
            .position(|(c, _)| c.widget.upcast_ref::<gtk::Widget>() == child)?;
        let y = (*layout.notes.get(i)?)?;
        let w = self.side_width(side) - 2 * CARD_MARGIN;
        let h = cards[i].0.height_for(w);
        Some(gdk::Rectangle::new(CARD_MARGIN, y + CARD_MARGIN, w, h))
    }

    /// Draws the meld-style bands linking this file's header and chunks on the left to their
    /// counterparts on the right, in the window's link map. `tops` is where this file's
    /// sections start on each side, in the link map's coordinates.
    pub fn draw_links(&self, cr: &cairo::Context, width: f64, height: f64, tops: [f64; 2]) {
        let fg = self.halves[0].widget.color();
        let body = [0, 1].map(|s| {
            let half = &self.halves[s];
            // When folded, the header is all there is.
            tops[s]
                + self
                    .body_y(s, &half.widget)
                    .unwrap_or(half.widget.height() as f64)
        });
        cr.set_line_width(1.0);
        let band = |cr: &cairo::Context, (l0, l1): (f64, f64), (r0, r1): (f64, f64)| {
            let (l1, r1) = (l1.max(l0), r1.max(r0));
            // If one end is off screen, only a stub on the other side, like meld.
            let off = |a: f64, b: f64| b < 0.0 || a > height;
            if off(r0, r1) {
                if l1 <= l0 + 1.0 {
                    return false;
                }
                rounded_stub(cr, 0.0, l0, l1, 1.0);
            } else if off(l0, l1) {
                if r1 <= r0 + 1.0 {
                    return false;
                }
                rounded_stub(cr, width, r0, r1, -1.0);
            } else {
                cr.move_to(-0.5, l0);
                cr.curve_to(width * 0.5, l0, width * 0.5, r0, width + 0.5, r0);
                cr.line_to(width + 0.5, r1);
                cr.curve_to(width * 0.5, r1, width * 0.5, l1, -0.5, l1);
                cr.close_path();
            }
            true
        };

        // The headers, so it's clear which files go together.
        let (r, g, b) = (fg.red() as f64, fg.green() as f64, fg.blue() as f64);
        if band(cr, (tops[0], body[0]), (tops[1], body[1])) {
            cr.set_source_rgba(r, g, b, 0.07);
            let _ = cr.fill();
        }

        let layout = self.layout.borrow();
        if self.sides().is_none() || self.folded.get() {
            return;
        }
        for chunk in &layout.chunks {
            let l = (
                body[0] + chunk.left.0 as f64 + 0.5,
                body[0] + chunk.left.1 as f64 - 0.5,
            );
            let r = (
                body[1] + chunk.right.0 as f64 + 0.5,
                body[1] + chunk.right.1 as f64 - 0.5,
            );
            if l.1.max(l.0) < 0.0 && r.1.max(r.0) < 0.0 || l.0 > height && r.0 > height {
                continue;
            }
            if !band(cr, l, r) {
                continue;
            }
            let (r, g, b) = kind_color(chunk.kind);
            cr.set_source_rgba(r, g, b, 0.28);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(r, g, b, 0.85);
            let _ = cr.stroke();
        }
    }

    /// One side's chunk borders, comment highlights and "hidden lines" bands.
    fn draw_decorations(&self, side: usize, cr: &cairo::Context, width: i32, _height: i32) {
        let layout = self.layout.borrow();
        if self.sides().is_none() {
            return;
        }
        let area = &self.halves[side].decorations;
        let w = width as f64;
        let hline = |y: f64| {
            cr.move_to(0.0, y);
            cr.line_to(w, y);
        };

        let lh = layout.line_height() as f64;
        for (card, loc) in self.cards.borrow().iter() {
            if card.comment.side.index() != side {
                continue;
            }
            let y0 = layout.line_y(side, loc.lines.start) as f64;
            let y1 = layout.line_y(side, loc.lines.end - 1) as f64 + lh;
            let (r, g, b) = if card.comment.resolved {
                RESOLVED_COLOR
            } else {
                COMMENT_COLOR
            };
            cr.set_source_rgba(r, g, b, 0.10);
            cr.rectangle(0.0, y0, w, y1 - y0);
            let _ = cr.fill();
            cr.set_source_rgba(r, g, b, 0.9);
            cr.rectangle(0.0, y0, 3.0, y1 - y0);
            let _ = cr.fill();
        }

        // Staged lines are hatched.
        let fg = area.color();
        let (r, g, b) = (fg.red() as f64, fg.green() as f64, fg.blue() as f64);
        for range in &self.vol.borrow().staged[side] {
            cr.save().ok();
            for line in range.clone() {
                cr.rectangle(0.0, layout.line_y(side, line) as f64, w, lh);
            }
            cr.clip();
            let y0 = layout.line_y(side, range.start) as f64;
            let y1 = layout.line_y(side, range.end - 1) as f64 + lh;
            const STEP: f64 = 7.0;
            let mut x = -(y1 - y0) - (y0 % STEP);
            while x < w {
                cr.move_to(x, y1);
                cr.line_to(x + (y1 - y0), y0);
                x += STEP;
            }
            cr.set_line_width(1.5);
            cr.set_source_rgba(r, g, b, 0.10);
            let _ = cr.stroke();
            cr.restore().ok();
        }

        cr.set_line_width(1.0);
        for chunk in &layout.chunks {
            let (r, g, b) = kind_color(chunk.kind);
            let (y0, y1) = [chunk.left, chunk.right][side];
            hline(y0 as f64 + 0.5);
            if y1 > y0 {
                hline(y1 as f64 - 0.5);
            }
            cr.set_source_rgba(r, g, b, 0.7);
            let _ = cr.stroke();
        }

        for gap in &layout.gaps {
            let (y, h) = (gap.y[side] as f64, gap.height as f64);
            cr.rectangle(0.0, y, w, h);
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.05);
            let _ = cr.fill();
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.25);
            cr.set_dash(&[3.0, 3.0], 0.0);
            hline(y + 0.5);
            hline(y + h - 0.5);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);

            let text = format!(
                "⋯  {} unchanged line{}  ⋯",
                gap.hidden,
                if gap.hidden == 1 { "" } else { "s" }
            );
            let text_layout = area.create_pango_layout(Some(&text));
            let (tw, th) = text_layout.pixel_size();
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.6);
            cr.move_to((w - tw as f64) / 2.0, y + (h - th as f64) / 2.0);
            pangocairo::functions::show_layout(cr, &text_layout);
        }
    }
}

impl Drop for FileView {
    fn drop(&mut self) {
        self.close_lsp();
    }
}

/// A line's text, without its newline.
fn line_text(buffer: &impl IsA<gtk::TextBuffer>, line: i32) -> String {
    let buffer = buffer.upcast_ref::<gtk::TextBuffer>();
    let start = buffer
        .iter_at_line(line)
        .unwrap_or_else(|| buffer.end_iter());
    let mut end = start;
    end.forward_to_line_end();
    buffer.text(&start, &end, true).to_string()
}

/// An LSP column: UTF-16 code units from the start of the line, as servers count them.
fn utf16_col(line: &str, char_offset: usize) -> u32 {
    line.chars()
        .take(char_offset)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

fn caption(text: &str) -> gtk::Label {
    let label = gtk::Label::builder().label(text).xalign(0.0).build();
    label.add_css_class("dim-label");
    label.add_css_class("caption");
    label
}

/// The first `n` lines of a snippet, with an ellipsis when there are more.
fn first_lines(text: &str, n: usize) -> String {
    let mut lines = text.lines();
    let mut kept: Vec<&str> = lines.by_ref().take(n).collect();
    if lines.next().is_some() {
        kept.push("…");
    }
    kept.join("\n")
}

fn message_label(text: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(72)
        .selectable(true)
        .build();
    label.add_css_class("lsp-message");
    label
}

/// A band hugging one edge of the link map (`dir` 1 for the left, -1 for the right), for a
/// chunk whose counterpart is off screen.
fn rounded_stub(cr: &cairo::Context, x: f64, y0: f64, y1: f64, dir: f64) {
    const RADIUS: f64 = 3.0;
    let q = std::f64::consts::FRAC_PI_2;
    if dir > 0.0 {
        cr.arc(x - 0.5, y0 + RADIUS, RADIUS, q * 3.0, 0.0);
        cr.arc(x - 0.5, y1 - RADIUS, RADIUS, 0.0, q);
    } else {
        cr.arc_negative(x + 0.5, y0 + RADIUS, RADIUS, q * 3.0, q * 2.0);
        cr.arc_negative(x + 0.5, y1 - RADIUS, RADIUS, q * 2.0, q);
    }
    cr.close_path();
}

/// Line numbers drawn by our own renderer: the built-in one squashes the numbers of hidden
/// lines on top of each other, and puts numbers at the top of the alignment padding instead
/// of next to the text.
fn add_line_numbers(view: &sourceview5::View, buffer: &sourceview5::Buffer, hidden: &gtk::TextTag) {
    // Not `GutterRendererText::new()`: the binding takes the floating reference it returns
    // as its own, so the gutter's ref_sink doesn't add one, the renderer is freed while still
    // in the gutter, and disposing the view loops forever trying to unparent it.
    let renderer = sourceview5::GutterRendererText::builder()
        .xalign(1.0)
        .yalign(1.0)
        .xpad(6)
        .css_classes(["line-numbers"])
        .build();
    let digits = buffer.line_count().max(10).to_string().len();
    renderer.connect_realize(move |renderer| {
        let (width, _) = GutterRendererTextExt::measure(renderer, &"9".repeat(digits));
        renderer.set_width_request(width + 2 * renderer.xpad());
    });
    let hidden = hidden.clone();
    renderer.connect_query_data(move |renderer, _, line| {
        let visible = renderer
            .buffer()
            .and_then(|b| b.iter_at_line(line as i32))
            .is_some_and(|iter| !(iter.has_tag(&hidden) || line == 0 && iter.is_end()));
        renderer.set_text(
            if visible {
                (line + 1).to_string()
            } else {
                String::new()
            }
            .as_str(),
        );
    });
    let gutter = sourceview5::prelude::ViewExt::gutter(view, gtk::TextWindowType::Left);
    gutter.insert(&renderer, 0);
}

fn fold_case(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Styles a status badge: its color says what happened to the file, its border how much of
/// that is staged.
pub fn style_status(label: &gtk::Label, status: char, staging: Option<Staging>) {
    let mut classes = vec!["status", status_class(status)];
    classes.extend(staging.map(Staging::css_class));
    label.set_css_classes(&classes);
    label.set_tooltip_text(staging.map(Staging::describe));
}

fn status_class(status: char) -> &'static str {
    match status {
        'A' | '?' => "status-added",
        'D' => "status-deleted",
        'R' | 'C' => "status-renamed",
        'U' => "status-conflict",
        _ => "status-modified",
    }
}
