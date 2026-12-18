use gtk::{glib, prelude::*};
use std::rc::Rc;

pub(super) struct Viewer {
    pub(super) widget: gtk::Box,
    toolbar: gtk::Box,
    path: gtk::Label,
    size: gtk::Label,
    search: Rc<Search>,
}

struct Search {
    view: gtk::TextView,
    strip: gtk::Box,
    entry: gtk::SearchEntry,
    feedback: gtk::Label,
}

#[derive(Clone, Copy)]
enum Direction {
    First,
    Next,
    Previous,
}

impl Viewer {
    pub(super) fn new() -> Self {
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        toolbar.add_css_class("viewer-bar");
        let path = gtk::Label::new(None);
        path.set_ellipsize(gtk::pango::EllipsizeMode::End);
        path.set_hexpand(true);
        path.set_xalign(0.0);
        path.add_css_class("filename");
        let size = gtk::Label::new(None);
        size.add_css_class("muted");
        let find = icon_button("system-search-symbolic", "현재 구간 검색");
        let copy = icon_button("edit-copy-symbolic", "현재 구간 원문 복사");
        toolbar.append(&path);
        toolbar.append(&size);
        toolbar.append(&find);
        toolbar.append(&copy);
        widget.append(&toolbar);

        let strip = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        strip.add_css_class("search-strip");
        let entry = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text("검색어")
            .build();
        entry.update_property(&[gtk::accessible::Property::Label("파일 내용 검색")]);
        let feedback = gtk::Label::new(None);
        feedback.add_css_class("muted");
        let previous = icon_button("go-up-symbolic", "이전 검색 결과");
        let next = icon_button("go-down-symbolic", "다음 검색 결과");
        strip.append(&entry);
        strip.append(&feedback);
        strip.append(&previous);
        strip.append(&next);
        widget.append(&strip);

        let view = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::None)
            .left_margin(26)
            .right_margin(26)
            .top_margin(20)
            .bottom_margin(20)
            .build();
        view.buffer().set_enable_undo(false);
        view.add_css_class("source");
        view.update_property(&[gtk::accessible::Property::Label("파일 내용")]);
        view.connect_map(|view| {
            view.grab_focus();
        });
        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&view)
            .build();
        widget.append(&scrolled);

        let search = Rc::new(Search {
            view,
            strip,
            entry,
            feedback,
        });
        find.connect_clicked(glib::clone!(
            #[weak]
            search,
            move |_| search.open()
        ));
        copy.connect_clicked(glib::clone!(
            #[weak]
            search,
            move |_| search.copy()
        ));
        search.entry.connect_changed(glib::clone!(
            #[weak]
            search,
            move |_| {
                search.select(Direction::First);
            }
        ));
        search.entry.connect_activate(glib::clone!(
            #[weak]
            search,
            move |_| {
                search.select(Direction::Next);
            }
        ));
        for (button, direction) in [(previous, Direction::Previous), (next, Direction::Next)] {
            button.connect_clicked(glib::clone!(
                #[weak]
                search,
                move |_| {
                    search.select(direction);
                }
            ));
        }
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_search = Rc::downgrade(&search);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(search) = weak_search.upgrade()
                && search.strip.is_visible()
            {
                search.strip.set_visible(false);
                search.view.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        widget.add_controller(keys);
        let viewer = Self {
            widget,
            toolbar,
            path,
            size,
            search,
        };
        viewer.clear();
        viewer
    }

    pub(super) fn show(&self, path: &str, text: &str) {
        self.clear();
        self.path.set_label(path);
        self.path.set_tooltip_text(Some(path));
        self.size.set_label(&format!("{} 바이트", text.len()));
        self.toolbar.set_sensitive(true);
        let buffer = self.search.view.buffer();
        buffer.set_text(text);
        buffer.place_cursor(&buffer.start_iter());
        self.search
            .view
            .scroll_to_mark(&buffer.get_insert(), 0.0, true, 0.0, 0.0);
        self.search.view.grab_focus();
    }

    pub(super) fn clear(&self) {
        self.search.strip.set_visible(false);
        self.search.entry.set_text("");
        self.search.view.buffer().set_text("");
        self.path.set_label("");
        self.path.set_tooltip_text(None);
        self.size.set_label("");
        self.toolbar.set_sensitive(false);
    }

    pub(super) fn find(&self) {
        if self.toolbar.is_sensitive() {
            self.search.open();
        }
    }

    pub(super) fn copy(&self) {
        if self.toolbar.is_sensitive() {
            self.search.copy();
        }
    }
}

impl Search {
    fn open(&self) {
        self.strip.set_visible(true);
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
    }

    fn copy(&self) {
        let buffer = self.view.buffer();
        let (start, end) = buffer.bounds();
        self.view
            .clipboard()
            .set_text(&buffer.text(&start, &end, true));
    }

    fn select(&self, direction: Direction) {
        let query = self.entry.text();
        let buffer = self.view.buffer();
        let (start, end) = buffer.bounds();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let selection = buffer.selection_bounds();
        let flags = gtk::TextSearchFlags::CASE_INSENSITIVE;
        let found = match direction {
            _ if query.is_empty() => None,
            Direction::First => start.forward_search(&query, flags, None),
            Direction::Next => selection
                .as_ref()
                .map_or(&cursor, |(_, end)| end)
                .forward_search(&query, flags, None)
                .or_else(|| start.forward_search(&query, flags, None)),
            Direction::Previous => selection
                .as_ref()
                .map_or(&cursor, |(start, _)| start)
                .backward_search(&query, flags, None)
                .or_else(|| end.backward_search(&query, flags, None)),
        };
        if let Some((start, end)) = found {
            buffer.select_range(&start, &end);
            self.view
                .scroll_to_mark(&buffer.get_insert(), 0.1, false, 0.0, 0.0);
            self.feedback.set_label("");
        } else {
            buffer.place_cursor(&cursor);
            self.feedback.set_label(if query.is_empty() {
                ""
            } else {
                "일치하는 항목 없음"
            });
        }
    }
}

pub(super) fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("flat");
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}
