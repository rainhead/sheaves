//! The day in a window: its entries, each with start or stop, the projects to
//! start a timer on, ranked as the core ranks them, and the way to other days.
//!
//! The window draws whatever state the core last reported. Actions go back to the
//! core through [`Action`]; nothing here decides anything.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use sheaves_core::ffi::TrackerSnapshot;
use sheaves_core::hours::HoursFormat;
use sheaves_core::sync_status::{SyncStatus, SyncTone};
use sheaves_core::tracked_entry::{EntryId, TimerTarget, TrackedEntry};
use sheaves_core::tracker::Connection;

use crate::budget;
use crate::format;
use crate::projects::ProjectList;

/// What the user asked for in the window.
#[derive(Clone, Debug)]
pub enum Action {
    Start(TimerTarget),
    Toggle(TrackedEntry),
    /// Open the editor for an entry's notes and total.
    Edit(TrackedEntry),
    /// Log time on the day on screen without a timer.
    LogTime,
    /// Ask to delete an entry, after the same confirmation as the editor's Delete.
    Delete(TrackedEntry),
    /// Open the entry's edit form in Kimai's web pages, to fix an overlap or a run
    /// longer than a day.
    FixInKimai(TrackedEntry),
    ShiftDay(i32),
    Today,
    Sync,
    OpenSettings,
    Quit,
}

pub struct Window {
    pub window: adw::ApplicationWindow,
    day: gtk::Label,
    total: gtk::Label,
    today: gtk::Label,
    banner: adw::Banner,
    budget: BudgetBar,
    entries: gtk::ListBox,
    no_entries: gtk::Label,
    projects: Rc<ProjectList>,
    no_projects: gtk::Label,
    status: SyncFooter,
    /// The hours label of each entry row, so the running one can tick without
    /// rebuilding the list under the pointer.
    hours: RefCell<Vec<(EntryId, gtk::Label)>>,
    shown_entries: RefCell<Vec<TrackedEntry>>,
    actions: async_channel::Sender<Action>,
    /// Only on offer on a day other than today.
    go_today: gio::SimpleAction,
    /// Until the first entries are drawn, the window has no better place to put
    /// the keyboard than on the first of them.
    focus_first: Cell<bool>,
}

/// The entry that ⌫ or Delete asks to delete when the row at `index` has the
/// keyboard. A locked entry can't be deleted, in Kimai or here, as on the Mac.
/// Whether a shortcut modifier is held. Caps Lock and Num Lock are not
/// shortcuts, and with either on `state` is never empty.
fn has_shortcut_modifier(state: gdk::ModifierType) -> bool {
    state.intersects(
        gdk::ModifierType::CONTROL_MASK
            | gdk::ModifierType::ALT_MASK
            | gdk::ModifierType::SHIFT_MASK
            | gdk::ModifierType::SUPER_MASK
            | gdk::ModifierType::META_MASK,
    )
}

/// Where the keyboard goes after the list changes from `before` to `after`,
/// when the row at `index` had it.
fn refocus(before: &[TrackedEntry], after: &[TrackedEntry], index: i32) -> i32 {
    usize::try_from(index)
        .ok()
        .and_then(|index| before.get(index))
        .and_then(|had| after.iter().position(|entry| entry.id == had.id))
        .and_then(|position| i32::try_from(position).ok())
        .unwrap_or(index)
}

fn deletable(entries: &[TrackedEntry], index: i32) -> Option<&TrackedEntry> {
    let index = usize::try_from(index).ok()?;
    entries.get(index).filter(|entry| !entry.is_locked)
}

impl Window {
    pub fn new(app: &adw::Application, actions: async_channel::Sender<Action>) -> Rc<Self> {
        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some("Previous day"));
        let forward = gtk::Button::from_icon_name("go-next-symbolic");
        forward.set_tooltip_text(Some("Next day"));
        // The day between its arrows, as the Mac's panel has it, rather than the
        // arrows at the window's edge and the day adrift in the middle. Beneath
        // it the day's total, and on any other day a way back to today, which
        // as a button of its own crowded a long date.
        let day = gtk::Label::new(None);
        day.add_css_class("heading");
        day.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let total = gtk::Label::new(None);
        total.add_css_class("caption");
        total.add_css_class("dim-label");
        total.set_ellipsize(gtk::pango::EllipsizeMode::End);
        // A link in a label rather than a link button, whose padding made the
        // header taller and the window wider.
        let today = gtk::Label::new(None);
        today.set_markup("<a href=\"today\">Back to today</a>");
        today.add_css_class("caption");
        today.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let below = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        below.set_halign(gtk::Align::Center);
        below.append(&total);
        below.append(&today);
        // A fixed width, so the arrows stay where they are as the day's name and
        // total change length: clicking back twice would otherwise miss the
        // second time. At least this wide, and clamped to it, with every label
        // in it shortened rather than allowed to widen it.
        const DAY_WIDTH: i32 = 170;
        let named = gtk::Box::new(gtk::Orientation::Vertical, 0);
        named.set_valign(gtk::Align::Center);
        named.set_size_request(DAY_WIDTH, -1);
        named.append(&day);
        named.append(&below);
        back.set_valign(gtk::Align::Center);
        forward.set_valign(gtk::Align::Center);
        let title = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        title.append(&back);
        let clamped = adw::Clamp::builder()
            .maximum_size(DAY_WIDTH)
            .tightening_threshold(DAY_WIDTH)
            .child(&named)
            .build();
        title.append(&clamped);
        title.append(&forward);
        let log_time = gtk::Button::from_icon_name("list-add-symbolic");
        log_time.set_tooltip_text(Some("Log time without a timer"));
        let settings = gtk::Button::from_icon_name("emblem-system-symbolic");
        settings.set_tooltip_text(Some("Settings"));

        let header = adw::HeaderBar::new();
        // Only + beside the day, at the start where GNOME puts "add": with
        // Settings there too, and the window's own buttons, the day could not be
        // centred at the window's usual width. Settings is in the footer, as on
        // the Mac.
        header.set_title_widget(Some(&title));
        header.pack_start(&log_time);

        let banner = adw::Banner::new("");

        let entries = gtk::ListBox::new();
        entries.add_css_class("boxed-list");
        entries.set_selection_mode(gtk::SelectionMode::None);
        let no_entries = gtk::Label::new(None);
        no_entries.add_css_class("dim-label");

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("Find a project or task"));
        let projects = {
            let actions = actions.clone();
            ProjectList::new(&search, move |target| {
                let _ = actions.try_send(Action::Start(target));
            })
        };

        let status = SyncFooter::new();
        let no_projects = no_projects_label();

        let column = gtk::Box::new(gtk::Orientation::Vertical, 12);
        column.set_margin_top(12);
        column.set_margin_bottom(12);
        column.set_margin_start(12);
        column.set_margin_end(12);
        let budget = BudgetBar::new();
        column.append(&budget.root);
        column.append(&entries);
        column.append(&no_entries);
        column.append(&heading("Start a timer"));
        column.append(&search);
        column.append(&projects.list);
        column.append(&no_projects);
        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(560);
        clamp.set_child(Some(&column));
        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_hscrollbar_policy(gtk::PolicyType::Never);
        scrolled.set_vexpand(true);
        scrolled.set_child(Some(&clamp));

        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        footer.set_margin_start(12);
        footer.set_margin_end(12);
        footer.set_margin_top(6);
        footer.set_margin_bottom(6);
        status.widget.set_hexpand(true);
        settings.add_css_class("flat");
        let quit = gtk::Button::from_icon_name("system-shutdown-symbolic");
        quit.set_tooltip_text(Some("Quit Sheaves"));
        quit.add_css_class("flat");
        footer.append(&status.widget);
        footer.append(&settings);
        footer.append(&quit);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&banner);
        body.append(&scrolled);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&body));
        toolbar.add_bottom_bar(&footer);

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Sheaves")
            .default_width(440)
            .default_height(680)
            .content(&toolbar)
            // The app lives in the top bar; closing the window only hides it.
            .hide_on_close(true)
            .build();

        let send = |action: Action| {
            let actions = actions.clone();
            move |_: &gtk::Button| {
                let _ = actions.try_send(action.clone());
            }
        };
        back.connect_clicked(send(Action::ShiftDay(-1)));
        forward.connect_clicked(send(Action::ShiftDay(1)));
        {
            let actions = actions.clone();
            // A link with nowhere to go: the click is the action.
            today.connect_activate_link(move |_, _| {
                let _ = actions.try_send(Action::Today);
                glib::Propagation::Stop
            });
        }
        settings.connect_clicked(send(Action::OpenSettings));
        quit.connect_clicked(send(Action::Quit));
        log_time.connect_clicked(send(Action::LogTime));
        {
            let actions = actions.clone();
            banner.connect_button_clicked(move |banner| {
                let action = if banner.button_label().as_deref() == Some("Settings") {
                    Action::OpenSettings
                } else {
                    Action::Sync
                };
                let _ = actions.try_send(action);
            });
        }

        let go_today = gio::SimpleAction::new("today", None);
        let this = Rc::new(Self {
            window,
            day,
            total,
            today,
            banner,
            budget,
            entries,
            no_entries,
            projects,
            no_projects,
            status,
            hours: RefCell::default(),
            shown_entries: RefCell::default(),
            actions,
            go_today,
            focus_first: Cell::new(true),
        });
        this.install_keys();
        this
    }

    /// The keyboard. Shortcuts that work anywhere in the window are actions with
    /// accelerators, so GNOME's shortcut conventions and any future shortcuts
    /// window see them. Alt+arrows rather than Ctrl+arrows for the day, as in
    /// GNOME's back and forward, because Ctrl+arrows move by word in the search
    /// field. ↑ ↓ and ⏎ on the entries are the list box's own.
    fn install_keys(self: &Rc<Self>) {
        let window = &self.window;
        let app = window.application().expect("the window has an application");
        let shortcuts = [
            ("log-time", Action::LogTime, "<Control>n"),
            ("settings", Action::OpenSettings, "<Control>comma"),
            ("previous-day", Action::ShiftDay(-1), "<Alt>Left"),
            ("next-day", Action::ShiftDay(1), "<Alt>Right"),
        ];
        for (name, action, accelerator) in shortcuts {
            let simple = gio::SimpleAction::new(name, None);
            self.when_free(&simple, action);
            window.add_action(&simple);
            app.set_accels_for_action(&format!("win.{name}"), &[accelerator]);
        }
        self.when_free(&self.go_today, Action::Today);
        window.add_action(&self.go_today);
        app.set_accels_for_action("win.today", &["<Alt>Home"]);

        let keys = gtk::EventControllerKey::new();
        {
            let this = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(this) = this.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if has_shortcut_modifier(state) || this.window.visible_dialog().is_some() {
                    return glib::Propagation::Proceed;
                }
                if key == gdk::Key::Escape {
                    this.window.close();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        self.window.add_controller(keys);

        // On the list of entries only, so a text field elsewhere keeps its own
        // Delete and BackSpace.
        let keys = gtk::EventControllerKey::new();
        {
            let this = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(this) = this.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let delete = matches!(
                    key,
                    gdk::Key::Delete | gdk::Key::KP_Delete | gdk::Key::BackSpace
                );
                if !delete || has_shortcut_modifier(state) {
                    return glib::Propagation::Proceed;
                }
                let index = this
                    .entries
                    .focus_child()
                    .and_downcast::<gtk::ListBoxRow>()
                    .map_or(-1, |row| row.index());
                let shown = this.shown_entries.borrow();
                match deletable(&shown, index) {
                    Some(entry) => {
                        let _ = this.actions.try_send(Action::Delete(entry.clone()));
                        glib::Propagation::Stop
                    }
                    None => glib::Propagation::Proceed,
                }
            });
        }
        self.entries.add_controller(keys);
    }

    /// Sends `action` when `simple` is activated and no dialog is over the window,
    /// whose own fields and buttons should not meet a shortcut meant for the day.
    fn when_free(self: &Rc<Self>, simple: &gio::SimpleAction, action: Action) {
        let this = Rc::downgrade(self);
        simple.connect_activate(move |_, _| {
            if let Some(this) = this.upgrade()
                && this.window.visible_dialog().is_none()
            {
                let _ = this.actions.try_send(action.clone());
            }
        });
    }

    pub fn render(&self, snapshot: &TrackerSnapshot) {
        let state = &snapshot.state;
        let format = hours_format(snapshot);

        let day = if snapshot.is_today {
            "Today".to_string()
        } else {
            format::day(state.day)
        };
        self.day.set_label(&day);
        self.total.set_label(&format!(
            "{} logged",
            format::hours(snapshot.total_hours, format)
        ));
        self.today.set_visible(!snapshot.is_today);
        self.go_today.set_enabled(!snapshot.is_today);

        self.render_banner(snapshot);
        self.status.show(snapshot);
        self.no_entries.set_label(if snapshot.is_today {
            "Nothing tracked yet today."
        } else {
            "Nothing tracked on this day."
        });

        if *self.shown_entries.borrow() != state.entries {
            self.rebuild_entries(
                &state.entries,
                state
                    .account
                    .as_ref()
                    .map(|account| account.server.as_str()),
            );
            *self.shown_entries.borrow_mut() = state.entries.clone();
        }
        for (id, label) in self.hours.borrow().iter() {
            if let Some(entry) = state.entries.iter().find(|entry| entry.id == *id) {
                label.set_label(&format::hours(entry.hours(state.now), format));
            }
        }

        self.budget.render(snapshot);
        self.projects.show(snapshot);
        self.no_projects.set_visible(
            snapshot.ordered_projects.is_empty()
                && snapshot.state.connection != Connection::NeedsCredentials,
        );
    }

    fn render_banner(&self, snapshot: &TrackerSnapshot) {
        let (title, button) = match &snapshot.state.connection {
            Connection::NeedsCredentials => (Some(NEEDS_TOKEN.to_string()), Some("Settings")),
            Connection::Offline { reason } => (Some(format!("Offline: {reason}")), Some("Retry")),
            Connection::Connecting | Connection::Online => (snapshot.notice.clone(), None),
        };
        // A banner reads its title as markup, and the reason is error text, which
        // can hold an `&` or a `<`.
        self.banner
            .set_title(&glib::markup_escape_text(title.as_deref().unwrap_or("")));
        self.banner.set_button_label(button);
        self.banner.set_revealed(title.is_some());
    }

    /// Whether the keyboard is in a text field that has something typed in it.
    fn typing_elsewhere(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.window)
            .and_dynamic_cast::<gtk::Editable>()
            .is_ok_and(|field| !field.text().is_empty())
    }

    fn rebuild_entries(&self, entries: &[TrackedEntry], server: Option<&str>) {
        // Rebuilding drops the row that had the keyboard, which would send it back
        // to the top of the window in the middle of a run of arrow presses. It goes
        // back to the same entry, wherever a sync has moved it; to the same place
        // when that entry has gone.
        let focused = self
            .entries
            .focus_child()
            .and_downcast::<gtk::ListBoxRow>()
            .map(|row| refocus(&self.shown_entries.borrow(), entries, row.index()));
        self.entries.remove_all();
        let mut hours = Vec::new();
        for entry in entries {
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&entry.task.name))
                .subtitle(glib::markup_escape_text(&subtitle(entry)))
                // The project on the first line and up to two of notes.
                .subtitle_lines(3)
                .activatable(!entry.is_locked)
                .build();
            // Beside the duration, as on the Mac, so the text of every row starts
            // at the same place.
            if entry.is_pending {
                // A local change Kimai has not acknowledged yet.
                let waiting = gtk::Image::from_icon_name("emblem-synchronizing-symbolic");
                waiting.set_tooltip_text(Some("Waiting to sync"));
                waiting.add_css_class("dim-label");
                row.add_suffix(&waiting);
            }
            if let Some(warning) = entry.warning() {
                // A button, because the fix is to open the entry in Kimai.
                let fix = gtk::Button::from_icon_name("dialog-warning-symbolic");
                fix.add_css_class("flat");
                fix.add_css_class("warning");
                fix.set_valign(gtk::Align::Center);
                match server.and_then(|server| entry.fix_address(server)) {
                    Some(_) => {
                        fix.set_tooltip_text(Some(&fix_tooltip(warning)));
                        let actions = self.actions.clone();
                        let warned = entry.clone();
                        fix.connect_clicked(move |_| {
                            let _ = actions.try_send(Action::FixInKimai(warned.clone()));
                        });
                    }
                    None => {
                        fix.set_tooltip_text(Some(&format!("{warning}. Not yet sent to Kimai")));
                        fix.set_sensitive(false);
                    }
                }
                row.add_suffix(&fix);
            }
            if entry.is_locked {
                // Invoiced in Kimai: it can be looked at, not changed.
                let lock = gtk::Image::from_icon_name("changes-prevent-symbolic");
                lock.set_tooltip_text(Some("Invoiced — Kimai won’t accept changes"));
                lock.add_css_class("dim-label");
                row.add_suffix(&lock);
            }
            if !entry.is_locked {
                let actions = self.actions.clone();
                let opened = entry.clone();
                row.connect_activated(move |_| {
                    let _ = actions.try_send(Action::Edit(opened.clone()));
                });
            }
            let label = gtk::Label::new(None);
            label.add_css_class("numeric");
            if entry.is_running {
                label.add_css_class("accent");
            }
            let toggle = gtk::Button::from_icon_name(if entry.is_running {
                "media-playback-stop-symbolic"
            } else {
                "media-playback-start-symbolic"
            });
            toggle.set_tooltip_text(Some(if entry.is_running {
                "Stop timer"
            } else {
                "Resume timer"
            }));
            toggle.add_css_class("flat");
            toggle.set_valign(gtk::Align::Center);
            toggle.set_sensitive(!entry.is_locked);
            let actions = self.actions.clone();
            let clicked = entry.clone();
            toggle.connect_clicked(move |_| {
                let _ = actions.try_send(Action::Toggle(clicked.clone()));
            });
            row.add_suffix(&label);
            row.add_suffix(&toggle);
            self.entries.append(&row);
            hours.push((entry.id, label));
        }
        self.entries.set_visible(!entries.is_empty());
        // Someone already typing a search keeps the keyboard where it is.
        if self.focus_first.get() && self.typing_elsewhere() {
            self.focus_first.set(false);
        }
        let keep = focused.or(self.focus_first.get().then_some(0));
        if let (Some(index), false) = (keep, entries.is_empty()) {
            self.focus_first.set(false);
            let last = entries.len() as i32 - 1;
            if let Some(row) = self.entries.row_at_index(index.clamp(0, last)) {
                row.grab_focus();
            }
        }
        self.no_entries.set_visible(entries.is_empty());
        *self.hours.borrow_mut() = hours;
    }
}

/// The budget of the project on the clock: how much is left and how much is gone.
/// It shows nothing unless there is a readable budget for that project, as on the
/// Mac, so an account without budgets has no empty bar.
struct BudgetBar {
    root: gtk::Box,
    project: gtk::Label,
    left: gtk::Label,
    bar: gtk::ProgressBar,
}

impl BudgetBar {
    fn new() -> Self {
        install_css();
        let project = gtk::Label::new(None);
        project.add_css_class("caption");
        project.add_css_class("dim-label");
        project.set_xalign(0.0);
        project.set_hexpand(true);
        project.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let left = gtk::Label::new(None);
        left.add_css_class("caption");
        left.add_css_class("numeric");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        line.append(&project);
        line.append(&left);
        let bar = gtk::ProgressBar::new();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.append(&line);
        root.append(&bar);
        root.set_visible(false);
        Self {
            root,
            project,
            left,
            bar,
        }
    }

    fn render(&self, snapshot: &TrackerSnapshot) {
        let shown = snapshot.running_entry.as_ref().and_then(|entry| {
            let budget = snapshot.state.budget_for(entry)?;
            let format = hours_format(snapshot);
            Some((entry, budget, budget::left(budget, format)?, format))
        });
        let Some((entry, budget, left, format)) = shown else {
            self.root.set_visible(false);
            return;
        };
        let detail = budget::detail(&entry.project.name, budget, format);
        self.project.set_label(&entry.project.name);
        self.left.set_label(&left.text);
        self.bar.set_fraction(budget.fraction_used());
        for widget in [self.left.upcast_ref::<gtk::Widget>(), self.bar.upcast_ref()] {
            for (class, applies) in [
                ("budget-over", left.over),
                ("budget-low", budget.is_running_low()),
            ] {
                if applies {
                    widget.add_css_class(class);
                } else {
                    widget.remove_css_class(class);
                }
            }
        }
        self.root.set_tooltip_text(Some(&detail));
        self.root
            .update_property(&[gtk::accessible::Property::Label(&detail)]);
        self.root.set_visible(true);
    }
}

/// Colours the bar and the figure as the Mac does: orange as the budget runs
/// low, red once it is overspent.
fn install_css() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "progressbar.budget-low > trough > progress { background-color: @warning_color; }\n\
         label.budget-low { color: @warning_color; }\n\
         progressbar.budget-over > trough > progress { background-color: @error_color; }\n\
         label.budget-over { color: @error_color; }",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn heading(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("heading");
    label.set_xalign(0.0);
    label.set_margin_top(12);
    label
}

/// The format for durations, as the core decides it for the signed-in account.
pub fn hours_format(snapshot: &TrackerSnapshot) -> HoursFormat {
    HoursFormat::for_account(snapshot.state.account.as_ref())
}

/// The project and its client on the first line, and the notes beneath:
/// "123 Industries · Online Store\nCheckout flow".
/// The tooltip of a row's warning mark when its run can be fixed in Kimai.
fn fix_tooltip(warning: &str) -> String {
    format!("{warning}. Fix in Kimai…")
}

/// Opens `address` in the user's browser.
pub fn open_address(parent: &impl IsA<gtk::Window>, address: &str) {
    gtk::UriLauncher::new(address).launch(Some(parent), gio::Cancellable::NONE, |result| {
        if let Err(error) = result {
            log::warn!("could not open the address: {error}");
        }
    });
}

fn subtitle(entry: &TrackedEntry) -> String {
    let mut subtitle = entry.target().project_label();
    if let Some(notes) = entry
        .notes
        .as_deref()
        .filter(|notes| !notes.trim().is_empty())
    {
        subtitle.push('\n');
        subtitle.push_str(notes.trim());
    }
    subtitle
}

/// What the core's sync status is called, in the words the Mac's footer uses.
pub fn status_words(status: &SyncStatus, now: jiff::Timestamp) -> String {
    match status {
        SyncStatus::NotConnected => "Not connected".to_string(),
        SyncStatus::Connecting => "Connecting…".to_string(),
        SyncStatus::Offline { queued: 0 } => "Offline".to_string(),
        SyncStatus::Offline { queued } => format!("Offline · {queued} queued"),
        SyncStatus::Syncing { pending } => format!("Syncing {pending}…"),
        SyncStatus::SyncedJustNow => "Synced just now".to_string(),
        SyncStatus::Synced { at: None } => "Synced".to_string(),
        SyncStatus::Synced { at: Some(at) } => {
            format!("Synced {}", format::ago(now.as_second() - at.as_second()))
        }
    }
}

/// The sentence the Mac's panel gives when there is no token.
pub const NEEDS_TOKEN: &str = "Sheaves needs a personal access token before it can track anything.";

/// Shown where the project list would be when Kimai has sent none.
pub fn no_projects_label() -> gtk::Label {
    let label = gtk::Label::new(Some("No projects yet — sync with Kimai."));
    label.add_css_class("dim-label");
    label.set_visible(false);
    label
}

/// The footer's sync line: a coloured dot and the words for the core's status.
pub struct SyncFooter {
    pub widget: gtk::Box,
    dot: gtk::Box,
    label: gtk::Label,
}

impl SyncFooter {
    pub fn new() -> Self {
        install_dot_style();
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("sync-dot");
        dot.set_valign(gtk::Align::Center);
        let label = gtk::Label::new(None);
        label.add_css_class("dim-label");
        label.add_css_class("caption");
        label.set_xalign(0.0);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        widget.append(&dot);
        widget.append(&label);
        Self { widget, dot, label }
    }

    pub fn show(&self, snapshot: &TrackerSnapshot) {
        let status = snapshot.state.sync_status();
        for class in ["sync-good", "sync-working", "sync-warning", "sync-idle"] {
            self.dot.remove_css_class(class);
        }
        self.dot.add_css_class(match status.tone() {
            SyncTone::Good => "sync-good",
            SyncTone::Working => "sync-working",
            SyncTone::Warning => "sync-warning",
            SyncTone::Idle => "sync-idle",
        });
        self.label
            .set_label(&status_words(&status, snapshot.state.now));
        // As on the Mac: why Kimai is unreachable, or what offline means.
        self.widget
            .set_tooltip_text(Some(&match &snapshot.state.connection {
                Connection::Offline { reason } => reason.clone(),
                _ => "Sheaves keeps working offline and sends changes when Kimai is reachable."
                    .to_string(),
            }));
    }
}

/// The dot's colours, the Mac's: green in step, yellow working, orange offline,
/// grey with no token. Added once for the display.
fn install_dot_style() {
    thread_local!(static INSTALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if INSTALLED.with(|installed| installed.replace(true)) {
        return;
    }
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        ".sync-dot { min-width: 8px; min-height: 8px; border-radius: 4px; }
         .sync-good { background-color: #33d17a; }
         .sync-working { background-color: #f6d32d; }
         .sync-warning { background-color: #ff7800; }
         .sync-idle { background-color: alpha(currentColor, 0.4); }",
    );
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_footer_words_are_the_macs() {
        let now = jiff::Timestamp::from_second(1_000_000).unwrap();
        let words = |status| status_words(&status, now);
        assert_eq!(words(SyncStatus::NotConnected), "Not connected");
        assert_eq!(words(SyncStatus::Connecting), "Connecting…");
        assert_eq!(words(SyncStatus::Offline { queued: 0 }), "Offline");
        assert_eq!(
            words(SyncStatus::Offline { queued: 3 }),
            "Offline · 3 queued"
        );
        assert_eq!(words(SyncStatus::Syncing { pending: 2 }), "Syncing 2…");
        assert_eq!(words(SyncStatus::SyncedJustNow), "Synced just now");
        assert_eq!(words(SyncStatus::Synced { at: None }), "Synced");
        let earlier = jiff::Timestamp::from_second(1_000_000 - 180).unwrap();
        assert_eq!(
            words(SyncStatus::Synced { at: Some(earlier) }),
            "Synced 3 minutes ago"
        );
    }

    use jiff::Timestamp;
    use sheaves_core::calendar_date::CalendarDate;
    use sheaves_core::models::Reference;

    fn entry(is_locked: bool, is_running: bool) -> TrackedEntry {
        TrackedEntry {
            id: EntryId::Server(1),
            project: Reference::new(1, "Online Store"),
            task: Reference::new(2, "Programming"),
            client: None,
            notes: None,
            spent_date: CalendarDate::new(2026, 11, 25),
            banked_hours: 1.0,
            is_running,
            timer_started_at: None,
            is_locked,
            is_billable: true,
            is_pending: false,
            updated_at: Timestamp::UNIX_EPOCH,
            runs: vec![EntryId::Server(1)],
            overlaps: false,
            ran_over_a_day: false,
            run_to_fix: None,
        }
    }

    #[test]
    fn a_warned_row_offers_the_fix_only_once_sent() {
        let mut warned = entry(false, false);
        warned.overlaps = true;
        warned.run_to_fix = Some(EntryId::Server(1));
        assert_eq!(warned.warning(), Some("Overlaps another timer"));
        assert_eq!(
            fix_tooltip(warned.warning().unwrap()),
            "Overlaps another timer. Fix in Kimai…"
        );
        assert_eq!(
            warned.fix_address("https://kimai.example").as_deref(),
            Some("https://kimai.example/en/timesheet/1/edit")
        );
        warned.run_to_fix = Some(EntryId::Local(Default::default()));
        assert_eq!(warned.fix_address("https://kimai.example"), None);
    }

    #[test]
    fn delete_picks_the_focused_entry_unless_it_is_locked() {
        let entries = [entry(false, false), entry(true, false), entry(false, true)];
        assert!(deletable(&entries, 0).is_some());
        assert!(deletable(&entries, 1).is_none(), "a locked entry stays");
        assert!(deletable(&entries, 2).is_some(), "a running one may go");
    }

    #[test]
    fn the_keyboard_follows_its_entry_when_a_row_is_inserted_above() {
        let mut a = entry(false, false);
        a.id = EntryId::Server(1);
        let mut b = entry(false, false);
        b.id = EntryId::Server(2);
        let mut new = entry(false, false);
        new.id = EntryId::Server(3);
        let before = [a.clone(), b.clone()];
        assert_eq!(refocus(&before, &[new, a.clone(), b], 1), 2);
        assert_eq!(refocus(&before, &[a], 1), 1, "gone: stays in place");
    }

    #[test]
    fn caps_lock_and_num_lock_are_not_shortcuts() {
        assert!(!has_shortcut_modifier(gdk::ModifierType::empty()));
        assert!(!has_shortcut_modifier(gdk::ModifierType::LOCK_MASK));
        assert!(has_shortcut_modifier(
            gdk::ModifierType::LOCK_MASK | gdk::ModifierType::CONTROL_MASK
        ));
    }

    fn with_notes(notes: Option<&str>) -> TrackedEntry {
        let mut entry = entry(false, false);
        entry.client = Some(Reference::new(3, "123 Industries"));
        entry.notes = notes.map(str::to_string);
        entry
    }

    #[test]
    fn notes_sit_beneath_the_project() {
        assert_eq!(
            subtitle(&with_notes(Some(" Checkout flow\n"))),
            "123 Industries · Online Store\nCheckout flow"
        );
    }

    #[test]
    fn no_notes_leave_only_the_project() {
        assert_eq!(subtitle(&with_notes(None)), "123 Industries · Online Store");
        assert_eq!(
            subtitle(&with_notes(Some("  "))),
            "123 Industries · Online Store"
        );
    }

    #[test]
    fn delete_with_nothing_focused_does_nothing() {
        let entries = [entry(false, false)];
        assert!(deletable(&entries, -1).is_none());
        assert!(deletable(&entries, 1).is_none());
    }
}
