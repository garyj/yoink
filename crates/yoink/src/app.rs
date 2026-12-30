//! The window: a search field, the history list, and a preview of the
//! selected item.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use gpui_kit::component::input::{Input, InputEvent, InputState, Paste};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Theme, ThemeMode};
use gpui_kit::{prelude::*, *};
use yoink_clipboard as clipboard;
use yoink_core::{HistoryStore, ItemKind};

use crate::ipc::Request;
use crate::text;
use crate::theme::ThemeChoice;
use crate::x11;
use gpui_kit::assets::IconName as Icons;

gpui_kit::actions!(
    yoink,
    [
        SelectPrev,
        SelectNext,
        PagePrev,
        PageNext,
        Confirm,
        CopyKeepOpen,
        Dismiss,
        DeleteItem,
        StartClear,
        ConfirmClear
    ]
);

const CONTEXT: &str = "Yoink";
const ROW_HEIGHT: f32 = 46.;
const PAGE_ROWS: usize = 8;
const INFO_HEIGHT: f32 = 128.;

const LIST_WIDTH: f32 = 400.;
/// Stands in for a tab in the search field, which drops tabs. A pasted tab is
/// part of the text the search has to match.
const TAB_STAND_IN: &str = "\u{2001}";

pub fn window_size() -> Size<Pixels> {
    size(px(920.), px(540.))
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("down", SelectNext, Some(CONTEXT)),
        KeyBinding::new("pageup", PagePrev, Some(CONTEXT)),
        KeyBinding::new("pagedown", PageNext, Some(CONTEXT)),
        KeyBinding::new("enter", Confirm, Some(CONTEXT)),
        KeyBinding::new("escape", Dismiss, Some(CONTEXT)),
        // Same depth as the input's own bindings and registered later, so it wins.
        KeyBinding::new("shift-delete", DeleteItem, Some("Yoink > Input")),
        KeyBinding::new("ctrl-shift-delete", StartClear, Some("Yoink > Input")),
        KeyBinding::new("shift-enter", ConfirmClear, Some("Yoink > Input")),
        KeyBinding::new("ctrl-enter", CopyKeepOpen, Some("Yoink > Input")),
    ]);
}

pub enum Message {
    Request(Request),
    HistoryChanged,
}

enum Kind {
    Text,
    Code,
    Link,
    Color(u32),
    Image {
        thumb: Arc<Image>,
        width: u32,
        height: u32,
    },
}

struct Row {
    id: i64,
    kind: Kind,
    title: SharedString,
    highlights: Vec<Range<usize>>,
    copied_at_ms: i64,
    first_copied_at_ms: i64,
}

enum Preview {
    Empty,
    Text {
        id: i64,
        body: SharedString,
        highlights: Vec<Range<usize>>,
        chars: usize,
        words: usize,
        lines: usize,
        shown_chars: usize,
    },
    Image {
        id: i64,
        image: Option<Arc<Image>>,
        bytes: usize,
    },
}

pub struct Yoink {
    store: Arc<Mutex<HistoryStore>>,
    clipboard: mpsc::Sender<clipboard::Write>,
    x11: mpsc::Sender<x11::Command>,
    search: Entity<InputState>,
    rows: Vec<Row>,
    total: usize,

    selected: usize,
    list_scroll: UniformListScrollHandle,
    preview: Preview,
    preview_scroll: ScrollHandle,
    /// Kept across searches, so clearing a search reuses decoded images.
    /// Reusing an `Arc<Image>` also keeps GPUI's decoded copy.
    thumbs: HashMap<i64, Arc<Image>>,
    /// Square list badges, cropped on a background thread.
    badges: HashMap<i64, Arc<Image>>,
    badges_pending: HashSet<i64>,
    shown: bool,
    confirming_clear: bool,
    theme: ThemeChoice,
    theme_file: PathBuf,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Yoink {
    pub fn new(
        store: Arc<Mutex<HistoryStore>>,
        clipboard: mpsc::Sender<clipboard::Write>,
        x11: mpsc::Sender<x11::Command>,
        theme_file: PathBuf,
        shown: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search text, links, and colors"));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.confirming_clear = false;
                    this.preview = Preview::Empty;
                    this.reload(cx);
                    this.select(0, cx);
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                apply_theme(this.theme, window, cx);
            }),
        ];
        let theme = ThemeChoice::load(&theme_file);
        apply_theme(theme, window, cx);
        search.update(cx, |search, cx| search.focus(window, cx));
        let mut this = Self {
            store,
            clipboard,
            x11,
            search,
            rows: Vec::new(),
            total: 0,

            selected: 0,
            list_scroll: UniformListScrollHandle::new(),
            preview: Preview::Empty,
            preview_scroll: ScrollHandle::new(),
            thumbs: HashMap::new(),
            badges: HashMap::new(),
            badges_pending: HashSet::new(),
            shown,
            confirming_clear: false,
            theme,
            theme_file,
            error: None,
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this.select(0, cx);
        this
    }

    pub fn handle(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        match message {
            Message::Request(Request::Toggle) if self.shown && window.is_window_active() => {
                self.hide(window, cx)
            }
            Message::Request(Request::Toggle | Request::Show) => self.show(window, cx),
            Message::Request(Request::Hide) => self.hide(window, cx),
            Message::Request(Request::Quit) => cx.quit(),
            Message::Request(Request::Ping) => {}
            Message::HistoryChanged => {
                let selected = self.rows.get(self.selected).map(|row| row.id);
                self.reload(cx);
                let index = selected
                    .and_then(|id| self.rows.iter().position(|row| row.id == id))
                    .unwrap_or(0);
                self.select(index, cx);
            }
        }
    }

    fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.shown {
            self.shown = true;
            self.confirming_clear = false;
            self.preview = Preview::Empty;
            self.reload(cx);
            self.select(0, cx);
            self.search.update(cx, |search, cx| {
                search.select_all(window, cx);
                search.focus(window, cx);
            });
        }
        self.send_window(window, |window, size| x11::Command::Show {
            window,
            width: size.width,
            height: size.height,
        });
    }

    pub fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shown = false;
        self.error = None;
        cx.notify();
        self.send_window(window, |window, _| x11::Command::Hide { window });
    }

    fn send_window(&self, window: &Window, command: impl FnOnce(u32, Size<u32>) -> x11::Command) {
        let Some(id) = x11::window_id(window) else {
            return;
        };
        let scale = window.scale_factor();
        let bounds = window.bounds().size;
        let physical = size(
            (f32::from(bounds.width) * scale) as u32,
            (f32::from(bounds.height) * scale) as u32,
        );
        let _ = self.x11.send(command(id, physical));
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        let thumbs = &mut self.thumbs;
        let result = (|| {
            let store = self.store.lock().unwrap();
            let total = store.count_matches(&query)?;

            let items = store.preview_page(&query, store.max_items(), 0)?;
            let rows = items
                .into_iter()
                .map(|item| {
                    let kind = match item.kind {
                        ItemKind::Image => {
                            let thumb = match thumbs.get(&item.id) {
                                Some(thumb) => thumb.clone(),
                                None => {
                                    let png = store.thumbnail(item.id)?.unwrap_or_default();
                                    let thumb = Arc::new(Image::from_bytes(ImageFormat::Png, png));
                                    thumbs.insert(item.id, thumb.clone());
                                    thumb
                                }
                            };
                            Kind::Image {
                                thumb,
                                width: item.width.unwrap_or(0),
                                height: item.height.unwrap_or(0),
                            }
                        }
                        ItemKind::Text => match text::hex_color(&item.text) {
                            Some(rgb) => Kind::Color(rgb),
                            None if text::is_link(&item.text) => Kind::Link,
                            None if text::looks_like_code(&item.text) => Kind::Code,
                            None => Kind::Text,
                        },
                    };
                    let title = match &kind {
                        Kind::Image { width, height, .. } => format!("Image {width} × {height}"),
                        Kind::Link => text::link_title(&item.text),
                        _ => text::title(&item.text),
                    };
                    Ok(Row {
                        id: item.id,
                        highlights: text::match_ranges(&title, &query),
                        title: title.into(),
                        kind,
                        copied_at_ms: item.last_copied_at_ms,
                        first_copied_at_ms: item.created_at_ms,
                    })
                })
                .collect::<yoink_core::Result<Vec<_>>>()?;
            yoink_core::Result::Ok((total, rows))
        })();
        match result {
            Ok((total, rows)) => {
                self.total = total;
                self.rows = rows;
                if query.is_empty() {
                    // The full list: drop images of deleted items.
                    let ids: HashSet<i64> = self.rows.iter().map(|row| row.id).collect();
                    self.thumbs.retain(|id, _| ids.contains(id));
                    self.badges.retain(|id, _| ids.contains(id));
                }
                self.crop_badges(cx);
            }
            Err(error) => self.error = Some(format!("Cannot load history: {error}").into()),
        }
        cx.notify();
    }

    /// Crops list badges for new images off the UI thread. A row shows its
    /// thumbnail until its badge is ready.
    fn crop_badges(&mut self, cx: &mut Context<Self>) {
        let missing: Vec<(i64, Arc<Image>)> = self
            .thumbs
            .iter()
            .filter(|(id, _)| !self.badges.contains_key(id) && !self.badges_pending.contains(id))
            .map(|(id, thumb)| (*id, thumb.clone()))
            .collect();
        if missing.is_empty() {
            return;
        }
        self.badges_pending
            .extend(missing.iter().map(|(id, _)| *id));
        cx.spawn(async move |this, cx| {
            let badges = cx
                .background_spawn(async move {
                    missing
                        .into_iter()
                        .map(|(id, thumb)| {
                            let png =
                                square_badge(&thumb.bytes).unwrap_or_else(|| thumb.bytes.clone());
                            (id, Arc::new(Image::from_bytes(ImageFormat::Png, png)))
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                for (id, badge) in badges {
                    this.badges_pending.remove(&id);
                    if this.thumbs.contains_key(&id) {
                        this.badges.insert(id, badge);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index.min(self.rows.len().saturating_sub(1));
        self.list_scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        self.load_preview(cx);
        cx.notify();
    }

    fn load_preview(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(self.selected) else {
            self.preview = Preview::Empty;
            return;
        };
        let id = row.id;
        match (&self.preview, &row.kind) {
            (Preview::Text { id: shown, .. } | Preview::Image { id: shown, .. }, _)
                if *shown == id => {}
            (_, Kind::Image { thumb, .. }) => {
                let thumb = thumb.clone();
                self.preview = Preview::Image {
                    id,
                    image: None,
                    bytes: 0,
                };
                self.preview_scroll = ScrollHandle::new();
                let store = self.store.clone();
                cx.spawn(async move |this, cx| {
                    let loaded = cx
                        .background_spawn(async move {
                            let data = store.lock().unwrap().image_data(id).ok()??;
                            let bytes = data.len();
                            Some((Arc::new(Image::from_bytes(ImageFormat::Png, data)), bytes))
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        if let Preview::Image {
                            id: shown,
                            image,
                            bytes,
                        } = &mut this.preview
                            && *shown == id
                        {
                            *image = Some(loaded.as_ref().map_or(thumb, |(full, _)| full.clone()));
                            *bytes = loaded.map_or(0, |(_, bytes)| bytes);
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            }
            _ => {
                let query = self.query(cx);
                let full = self.store.lock().unwrap().get(id).ok().flatten();
                let full = full.map(|item| item.text).unwrap_or_default();
                let chars = full.chars().count();
                let body: String = full.chars().take(text::PREVIEW_CHARS).collect();
                self.preview = Preview::Text {
                    id,
                    highlights: text::match_ranges(&body, &query),
                    shown_chars: body.chars().count(),
                    lines: full.trim_end().lines().count().max(1),
                    words: full.split_whitespace().count(),
                    chars,
                    body: body.into(),
                };
                self.preview_scroll = ScrollHandle::new();
            }
        }
    }

    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_sub(1), cx);
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected + 1, cx);
    }

    fn page_prev(&mut self, _: &PagePrev, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_sub(PAGE_ROWS), cx);
    }

    fn page_next(&mut self, _: &PageNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected + PAGE_ROWS, cx);
    }

    /// The input's own paste turns each line break into a space, and a copied
    /// line that ends in one then matches nothing. `replace` drops them.
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let text = text.replace('\t', TAB_STAND_IN);
        self.search
            .update(cx, |search, cx| search.replace(text, window, cx));
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().replace(TAB_STAND_IN, "\t")
    }

    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirming_clear {
            self.confirming_clear = false;
            cx.notify();
        } else if !self.search.read(cx).value().is_empty() {
            self.search
                .update(cx, |search, cx| search.set_value("", window, cx));
            self.preview = Preview::Empty;
            self.reload(cx);
            self.select(0, cx);
        } else {
            self.hide(window, cx);
        }
    }

    fn confirm(&mut self, _: &Confirm, _: &mut Window, cx: &mut Context<Self>) {
        // Deleting everything needs Shift+Enter or a click, so a habitual Enter
        // cannot do it.
        if !self.confirming_clear {
            self.copy_selected(true, cx);
        }
    }

    fn copy_keep_open(&mut self, _: &CopyKeepOpen, _: &mut Window, cx: &mut Context<Self>) {
        if !self.confirming_clear {
            self.copy_selected(false, cx);
        }
    }

    fn copy_selected(&mut self, hide: bool, cx: &mut Context<Self>) {
        let Some(id) = self.rows.get(self.selected).map(|row| row.id) else {
            return;
        };
        let store = self.store.clone();
        let clipboard = self.clipboard.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { copy_item(&store, &clipboard, id) })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(()) if hide => {
                    this.search
                        .update(cx, |search, cx| search.set_value("", window, cx));
                    this.hide(window, cx);
                }
                Ok(()) => {
                    this.error = None;
                    cx.notify();
                }
                Err(error) => {
                    this.error = Some(format!("Cannot copy item: {error}").into());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn delete_selected(&mut self, _: &DeleteItem, _: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.rows.get(self.selected).map(|row| row.id) else {
            return;
        };
        if let Err(error) = self.store.lock().unwrap().remove(id) {
            self.error = Some(format!("Cannot remove item: {error}").into());
        }
        self.reload(cx);
        self.select(self.selected, cx);
    }

    fn start_clear(&mut self, _: &StartClear, _: &mut Window, cx: &mut Context<Self>) {
        if self.total > 0 && self.search.read(cx).value().is_empty() {
            self.confirming_clear = true;
            cx.notify();
        }
    }

    fn confirm_clear(&mut self, _: &ConfirmClear, _: &mut Window, cx: &mut Context<Self>) {
        if self.confirming_clear {
            self.clear_history(cx);
        }
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.confirming_clear = false;
        if let Err(error) = self.store.lock().unwrap().clear() {
            self.error = Some(format!("Cannot clear history: {error}").into());
        }
        self.reload(cx);
        self.select(0, cx);
    }

    fn next_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.theme = self.theme.next();
        apply_theme(self.theme, window, cx);
        if let Err(error) = self.theme.save(&self.theme_file) {
            self.error = Some(format!("Cannot save theme: {error}").into());
        }
        cx.notify();
    }
}

fn copy_item(
    store: &Mutex<HistoryStore>,
    clipboard: &mpsc::Sender<clipboard::Write>,
    id: i64,
) -> Result<(), String> {
    let (item, png) = {
        let store = store.lock().unwrap();
        let item = store
            .get(id)
            .map_err(|e| e.to_string())?
            .ok_or("item no longer exists")?;
        let png = match item.kind {
            ItemKind::Text => None,
            ItemKind::Image => Some(
                store
                    .image_data(id)
                    .map_err(|e| e.to_string())?
                    .ok_or("image data missing")?,
            ),
        };
        (item, png)
    };
    let content = match png {
        None => clipboard::Content::Text(item.text),
        Some(png) => clipboard::decode_image(png)?,
    };
    let (reply, result) = mpsc::channel();
    clipboard
        .send(clipboard::Write { content, reply })
        .map_err(|_| "clipboard worker is unavailable")?;
    result
        .recv()
        .map_err(|_| "clipboard worker stopped before completing the copy")?
}

/// Colors that the component theme does not cover.
struct Palette {
    background: Hsla,
    panel: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    faint: Hsla,
    accent: Hsla,
    selected: Hsla,
    hover: Hsla,
    chip: Hsla,
    /// Outlines that must read against any content: swatches, images, keycaps.
    edge: Hsla,
    danger: Hsla,
    /// The chip behind search matches.
    matched: Hsla,
}

impl Palette {
    fn new(dark: bool) -> Self {
        let accent = rgb(0xff9f1a).into();
        if dark {
            Self {
                background: rgb(0x16171b).into(),
                panel: rgb(0x1d1e24).into(),
                border: hsla(0., 0., 1., 0.11),
                text: rgb(0xeceef2).into(),
                muted: rgb(0xb4b8c2).into(),
                faint: rgb(0xb0b5bf).into(),
                accent,
                selected: hsla(0., 0., 1., 0.13),
                edge: hsla(0., 0., 1., 0.14),
                hover: hsla(0., 0., 1., 0.04),
                chip: hsla(0., 0., 1., 0.06),
                danger: rgb(0xe5484d).into(),
                matched: hsla(35. / 360., 1., 0.55, 0.32),
            }
        } else {
            Self {
                background: rgb(0xf4f4f5).into(),
                panel: rgb(0xffffff).into(),
                border: hsla(0., 0., 0., 0.11),
                text: rgb(0x1c1d22).into(),
                muted: rgb(0x55585e).into(),
                faint: rgb(0x6b6e73).into(),
                accent: rgb(0xf08a00).into(),
                selected: hsla(0., 0., 0., 0.1),
                edge: hsla(0., 0., 0., 0.12),
                hover: hsla(0., 0., 0., 0.035),
                chip: hsla(0., 0., 0., 0.05),
                danger: rgb(0xd93a31).into(),
                matched: hsla(35. / 360., 1., 0.5, 0.28),
            }
        }
    }
}

fn apply_theme(choice: ThemeChoice, window: &mut Window, cx: &mut App) {
    match choice {
        ThemeChoice::System => Theme::sync_system_appearance(Some(window), cx),
        ThemeChoice::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        ThemeChoice::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
    Theme::update(cx, |theme| {
        let palette = Palette::new(theme.mode.is_dark());
        theme.font_size = px(15.);
        theme.background = palette.background;
        theme.foreground = palette.text;
        theme.caret = palette.accent;
        theme.selection = palette.accent.opacity(0.3);
        theme.ring = palette.accent;
        theme.cursor_blink = gpui_kit::base::input::CursorBlink::steady();
        theme.muted_foreground = palette.faint;
        theme.scrollbar = transparent_black();
        theme.scrollbar_thumb = palette.text.opacity(0.3);
        theme.scrollbar_thumb_hover = palette.text.opacity(0.45);
    });
}

impl Render for Yoink {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::new(cx.theme().mode.is_dark());
        div()
            .key_context(CONTEXT)
            .capture_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::page_prev))
            .on_action(cx.listener(Self::page_next))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::copy_keep_open))
            .on_action(cx.listener(Self::delete_selected))
            .on_action(cx.listener(Self::start_clear))
            .on_action(cx.listener(Self::confirm_clear))
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.background)
            .text_color(palette.text)
            .border_1()
            .border_color(palette.border)
            .child(self.render_header(&palette, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .border_t_1()
                    .border_color(palette.border)
                    .map(|body| {
                        if self.rows.is_empty() {
                            body.child(self.render_empty(&palette, cx))
                        } else {
                            body.child(self.render_list(&palette, cx))
                                .child(self.render_preview(&palette, window, cx))
                        }
                    }),
            )
            .when_some(self.error.clone(), |root, error| {
                root.child(
                    div()
                        .px_4()
                        .py_2()
                        .border_t_1()
                        .border_color(palette.border)
                        .text_sm()
                        .text_color(palette.danger)
                        .child(error),
                )
            })
            .child(self.render_footer(&palette, cx))
    }
}

impl Yoink {
    fn render_header(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let count = if self.search.read(cx).value().is_empty() {
            format!(
                "{} {}",
                text::thousands(self.total),
                plural(self.total, "item", "items")
            )
        } else {
            format!(
                "{} {}",
                text::thousands(self.total),
                plural(self.total, "match", "matches")
            )
        };
        div()
            .h(px(60.))
            .flex_none()
            .flex()
            .items_center()
            .gap_3()
            .pl(px(19.))
            .pr_6()
            .child(
                Icon::new(Icons::Search)
                    .size(px(18.))
                    .text_color(palette.muted),
            )
            .child(
                div().flex_1().child(
                    Input::new(&self.search)
                        .appearance(false)
                        .large()
                        .cleanable(false),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(84.))
                    .text_right()
                    .text_size(px(12.5))
                    .text_color(palette.faint)
                    .child(count),
            )
    }

    fn render_list(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let now = clipboard::now_ms();
        div()
            .relative()
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(palette.border)
            .child(
                uniform_list(
                    "history",
                    self.rows.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        let palette = Palette::new(cx.theme().mode.is_dark());
                        range
                            .map(|index| this.render_row(index, now, &palette, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.list_scroll)
                .py_2()
                .size_full(),
            )
            .child(edge_fade(palette.background, true))
            .child(edge_fade(palette.background, false))
            .child(Scrollbar::vertical(&self.list_scroll))
    }

    fn render_row(
        &self,
        index: usize,
        now: i64,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = &self.rows[index];
        let selected = index == self.selected;
        let hover = palette.hover;
        let title = StyledText::new(row.title.clone()).with_highlights(
            row.highlights.iter().cloned().map(|range| {
                (
                    range,
                    HighlightStyle {
                        background_color: Some(palette.matched),
                        ..Default::default()
                    },
                )
            }),
        );
        div()
            .id(index)
            .h(px(ROW_HEIGHT))
            .pl_2()
            .pr_3p5()
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_2p5()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .when(selected, |row| {
                        row.bg(palette.selected).child(
                            div()
                                .absolute()
                                .left(px(2.))
                                .top(px(11.))
                                .bottom(px(11.))
                                .w(px(3.))
                                .rounded(px(1.5))
                                .bg(palette.accent),
                        )
                    })
                    .when(!selected, |row| row.hover(move |style| style.bg(hover)))
                    .child(self.render_badge(row, palette))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(14.))
                            .text_color(if selected {
                                palette.text
                            } else {
                                palette.text.opacity(0.92)
                            })
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(30.))
                            .text_right()
                            .text_size(px(12.))
                            .text_color(if selected {
                                palette.text
                            } else {
                                palette.faint
                            })
                            .child(text::ago_short(now, row.copied_at_ms)),
                    ),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.select(index, cx);
                this.search
                    .update(cx, |search, cx| search.focus(window, cx));
                if event.click_count() >= 2 {
                    this.copy_selected(!event.modifiers().control, cx);
                }
            }))
            .into_any_element()
    }

    fn render_badge(&self, row: &Row, palette: &Palette) -> AnyElement {
        let frame = || {
            div()
                .size(px(26.))
                .flex_none()
                .rounded(px(6.))
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center()
        };
        let icon = |name: Icons| {
            frame()
                .bg(palette.chip)
                .child(
                    Icon::new(name)
                        .size(px(14.))
                        .text_color(palette.text.opacity(0.78)),
                )
                .into_any_element()
        };
        match &row.kind {
            Kind::Text => icon(Icons::TextAlignStart),
            Kind::Code => icon(Icons::Braces),
            Kind::Link => icon(Icons::Link),
            Kind::Color(rgb_value) => frame()
                .border_1()
                .border_color(palette.edge)
                .bg(rgb(*rgb_value))
                .into_any_element(),
            Kind::Image { thumb, .. } => frame()
                .border_1()
                .border_color(palette.border)
                .child(img(self.badges.get(&row.id).unwrap_or(thumb).clone()).size_full())
                .into_any_element(),
        }
    }

    fn render_preview(
        &self,
        palette: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now = clipboard::now_ms();
        let Some(row) = self.rows.get(self.selected) else {
            return div().flex_1().into_any_element();
        };
        let mono = cx.theme().mono_font_family.clone();
        let mut facts: Vec<(&'static str, SharedString)> = Vec::new();
        let body = match (&row.kind, &self.preview) {
            (Kind::Color(value), _) => {
                facts.push(("Type", "Color".into()));
                facts.push((
                    "Value",
                    format!(
                        "#{value:06x} · rgb({}, {}, {})",
                        value >> 16 & 0xff,
                        value >> 8 & 0xff,
                        value & 0xff
                    )
                    .into(),
                ));
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_4()
                    .child(
                        div()
                            .size(px(144.))
                            .rounded(px(18.))
                            .border_1()
                            .border_color(palette.edge)
                            .shadow_lg()
                            .bg(rgb(*value)),
                    )
                    .child(
                        div()
                            .text_lg()
                            .font_family(mono.clone())
                            .child(row.title.clone()),
                    )
                    .into_any_element()
            }
            (
                Kind::Image {
                    thumb,
                    width,
                    height,
                    ..
                },
                Preview::Image { image, bytes, .. },
            ) => {
                facts.push(("Type", "Image".into()));
                let size = if *bytes > 0 {
                    format!("{width} × {height} pixels · {}", human_bytes(*bytes))
                } else {
                    format!("{width} × {height} pixels")
                };
                let caption: SharedString = size.into();
                facts.push(("Format", "PNG".into()));
                let image = image.clone().unwrap_or_else(|| thumb.clone());
                let fitted = fit_image(*width, *height, preview_area(window));
                div()
                    .size_full()
                    .p_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2p5()
                    .child(
                        img(image)
                            .w(fitted.width)
                            .h(fitted.height)
                            .rounded(px(6.))
                            .border_1()
                            .border_color(palette.edge),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(palette.faint)
                            .child(caption),
                    )
                    .into_any_element()
            }
            (
                kind,
                Preview::Text {
                    body,
                    highlights,
                    chars,
                    words,
                    lines,
                    shown_chars,
                    ..
                },
            ) => {
                let link = matches!(kind, Kind::Link);
                let kind_name = match kind {
                    Kind::Link => "Link",
                    Kind::Code => "Code",
                    _ => "Text",
                };
                facts.push(("Type", kind_name.into()));
                facts.push((
                    "Length",
                    format!(
                        "{} {} · {} {} · {} {}",
                        text::thousands(*chars),
                        plural(*chars, "character", "characters"),
                        text::thousands(*words),
                        plural(*words, "word", "words"),
                        text::thousands(*lines),
                        plural(*lines, "line", "lines")
                    )
                    .into(),
                ));
                let monospace = *lines > 1;

                let styled = StyledText::new(body.clone()).with_highlights(
                    highlights.iter().cloned().map(|range| {
                        (
                            range,
                            HighlightStyle {
                                background_color: Some(palette.matched),
                                ..Default::default()
                            },
                        )
                    }),
                );
                let scroll_area =
                    div()
                        .id("preview")
                        .track_scroll(&self.preview_scroll)
                        .when(monospace, |body| {
                            // A column flexbox keeps the code at its natural width,
                            // so long lines widen the scroll area instead of clipping.
                            body.overflow_scroll().flex().flex_col().items_start()
                        })
                        .when(!monospace, |body| {
                            body.size_full().overflow_y_scroll().px_6().py_6()
                        })
                        .when(monospace, |body| body.flex_1().min_h_0().px_4().py_3p5())
                        .child(
                            div()
                                .when(!monospace, |text| text.w_full())
                                .when(monospace, |text| {
                                    text.flex_none()
                                        .whitespace_nowrap()
                                        .pr_6()
                                        .font_family(mono.clone())
                                        .text_size(px(13.))
                                        .line_height(px(21.))
                                })
                                .when(!monospace, |text| {
                                    text.text_size(px(17.)).line_height(px(27.))
                                })
                                .when(link, |text| text.text_color(palette.accent))
                                .child(styled),
                        )
                        .when(shown_chars < chars, |body| {
                            body.child(div().pt_4().text_xs().text_color(palette.faint).child(
                                format!(
                                    "Showing the first {} of {} characters",
                                    text::thousands(*shown_chars),
                                    text::thousands(*chars)
                                ),
                            ))
                        });
                if monospace {
                    let well = palette.background;
                    // The well fills the pane; its edge fade and scrollbar mark long lines.
                    div()
                        .size_full()
                        .p_4()
                        .child(
                            div()
                                .relative()
                                .size_full()
                                .flex()
                                .flex_col()
                                .rounded(px(8.))
                                .overflow_hidden()
                                .bg(well)
                                .border_1()
                                .border_color(palette.border)
                                .child(scroll_area)
                                // Over empty space the fade is invisible, so it needs
                                // no overflow check.
                                .child(div().absolute().top_0().bottom_0().right_0().w(px(48.)).bg(
                                    linear_gradient(
                                        90.,
                                        linear_color_stop(well.opacity(0.), 0.),
                                        linear_color_stop(well, 1.),
                                    ),
                                ))
                                .child(
                                    Scrollbar::new(&self.preview_scroll)
                                        .mode(ScrollbarMode::Always),
                                ),
                        )
                        .into_any_element()
                } else {
                    scroll_area.into_any_element()
                }
            }
            _ => div().into_any_element(),
        };
        let when = |ms: i64| -> SharedString {
            format!("{} · {}", text::clock(now, ms), text::ago_long(now, ms)).into()
        };
        facts.push(("Last copied", when(row.copied_at_ms)));
        if row.first_copied_at_ms < row.copied_at_ms - 60_000 {
            facts.push(("First copied", when(row.first_copied_at_ms)));
        }

        let information = div()
            .flex_none()
            .h(px(INFO_HEIGHT))
            .px_6()
            .pt_4()
            .border_t_1()
            .border_color(palette.border)
            .child(
                div()
                    .pb_2()
                    .text_size(px(11.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(palette.faint)
                    .child("INFORMATION"),
            )
            .children(facts.into_iter().map(|(label, value)| {
                div()
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .text_size(px(13.))
                    .child(
                        div()
                            .w(px(96.))
                            .flex_none()
                            .text_color(palette.muted)
                            .child(label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(palette.text.opacity(0.9))
                            .child(value),
                    )
            }));

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(palette.panel)
            .child(div().relative().flex_1().min_h_0().child(body).when(
                matches!(self.preview, Preview::Text { lines: 1, .. }),
                |body| body.child(Scrollbar::vertical(&self.preview_scroll)),
            ))
            .child(information)
            .into_any_element()
    }

    fn render_empty(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value();
        let (icon, title, description): (Icons, SharedString, SharedString) = if query.is_empty() {
            (
                Icons::ClipboardList,
                "Nothing yoinked yet".into(),
                "Copy text or an image in any app and it appears here. Your yoink shortcut opens this window.".into(),
            )
        } else {
            (
                Icons::SearchX,
                format!("No matches for \u{201c}{query}\u{201d}").into(),
                "Search looks through text, links, and colors. Images are not searchable.".into(),
            )
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .size(px(56.))
                    .rounded_full()
                    .bg(palette.selected)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(icon)
                            .size(px(24.))
                            .text_color(palette.text.opacity(0.7)),
                    ),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(13.5))
                    .text_color(palette.muted)
                    .child(description),
            )
    }

    fn render_footer(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = |keys: &[&'static str], label: &'static str, primary: bool| {
            let color = if primary { palette.text } else { palette.muted };
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .children(
                    keys.iter()
                        .map(|key| keycap(key, palette).text_color(color)),
                )
                .when(!label.is_empty(), |hint| {
                    hint.child(div().text_size(px(13.)).text_color(color).child(label))
                })
        };
        let footer = div()
            .h(px(46.))
            .flex_none()
            .flex()
            .items_center()
            .gap_6()
            .pl(px(19.))
            .pr_3p5()
            .border_t_1()
            .border_color(palette.border);
        let (danger, hover) = (palette.danger, palette.hover);

        if self.confirming_clear {
            let count = format!(
                "{} {}",
                text::thousands(self.total),
                plural(self.total, "item", "items")
            );
            let dark = cx.theme().mode.is_dark();
            // Darker than `danger` so white text on it reaches 4.5:1.
            let confirm_red: Hsla = rgb(0xc42b36).into();
            return footer
                .bg(if dark { rgb(0x3f1214) } else { rgb(0xffe4e6) })
                .border_color(if dark { rgb(0x7f1d1d) } else { rgb(0xfecdd3) })
                .child(
                    div()
                        .flex_1()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if dark { rgb(0xfecdd3) } else { rgb(0x991b1b) })
                        .child(format!("Delete all {count}? This cannot be undone.")),
                )
                .child(
                    div()
                        .id("cancel-clear")
                        .h(px(30.))
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(7.))
                        .cursor_pointer()
                        .border_1()
                        .border_color(palette.edge)
                        .bg(palette.panel)
                        .hover(move |style| style.bg(hover))
                        .text_size(px(13.))
                        .text_color(palette.text)
                        .child(keycap("Esc", palette))
                        .child("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming_clear = false;
                            cx.notify();
                        })),
                )
                .child(div().flex().gap_1().children(["Shift", "Enter"].map(|key| {
                    keycap(key, palette)
                        .bg(white().opacity(if dark { 0.14 } else { 0.7 }))
                        .text_color(if dark { rgb(0xfecdd3) } else { rgb(0x991b1b) })
                })))
                .child(
                    div()
                        .id("confirm-clear")
                        .h(px(30.))
                        .px_3p5()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(px(7.))
                        .cursor_pointer()
                        .bg(confirm_red)
                        .hover(move |style| style.bg(confirm_red.opacity(0.88)))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(white())
                        .child(format!("Delete {count}"))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_history(cx))),
                );
        }

        let searching = !self.search.read(cx).value().is_empty();
        let has_rows = !self.rows.is_empty();
        footer
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap_6()
                    .when(has_rows, |hints| {
                        hints
                            .child(hint(&["Enter"], "Copy and hide", true))
                            .child(hint(&["Ctrl", "Enter"], "Copy", false))
                            .child(hint(&["↑", "↓"], "Navigate", false))
                            .child(hint(&["Shift", "Del"], "Delete", false))
                    })
                    .child(hint(
                        &["Esc"],
                        if searching { "Clear search" } else { "Close" },
                        !has_rows,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.render_theme_button(palette, cx))
                    .when(self.total > 0 && !searching, |buttons| {
                        buttons.child(
                            div()
                                .id("clear")
                                .h(px(30.))
                                .px_2p5()
                                .border_1()
                                .border_color(palette.edge)
                                .tooltip(|window, cx| {
                                    Tooltip::new("Delete all history (Ctrl+Shift+Delete)")
                                        .build(window, cx)
                                })
                                .flex()
                                .items_center()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .gap_1p5()
                                .text_size(px(13.))
                                .text_color(palette.text.opacity(0.75))
                                .hover(move |style| style.text_color(danger).bg(hover))
                                .child(Icon::new(Icons::Trash).size(px(15.)))
                                .child("Delete all")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_clear = true;
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn render_theme_button(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let (text, hover) = (palette.text, palette.hover);
        div()
            .id("theme")
            .size(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .border_1()
            .border_color(palette.edge)
            .cursor_pointer()
            .text_color(text.opacity(0.75))
            .hover(move |style| style.text_color(text).bg(hover))
            .tooltip(move |window, cx| {
                Tooltip::new(format!("Theme: {}", theme.name())).build(window, cx)
            })
            .child(Icon::new(theme.icon()).size(px(15.)))
            .on_click(cx.listener(|this, _, window, cx| this.next_theme(window, cx)))
    }
}

fn keycap(key: &'static str, palette: &Palette) -> Div {
    div()
        .min_w(px(24.))
        .h(px(24.))
        .px_1p5()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(5.))
        .bg(palette.chip)
        .border_1()
        .border_color(palette.edge)
        .text_size(px(12.))
        .text_color(palette.muted)
        .child(key)
}

/// The space the image preview can fill: the pane right of the list, above
/// the Information table, inside a 24 px margin and above the size caption.
fn preview_area(window: &Window) -> Size<Pixels> {
    let viewport = window.viewport_size();
    size(
        viewport.width - px(LIST_WIDTH + 2. + 48.),
        viewport.height - px(60. + 46. + INFO_HEIGHT + 4. + 48. + 26.),
    )
}

/// The largest size with the image's aspect ratio that fits `area`, never
/// enlarging the image.
fn fit_image(width: u32, height: u32, area: Size<Pixels>) -> Size<Pixels> {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (f32::from(area.width) / width)
        .min(f32::from(area.height) / height)
        .min(1.);
    size(px(width * scale), px(height * scale))
}

/// Fades rows into the list edge, so a partly scrolled row reads as cut off
/// on purpose.
fn edge_fade(background: Hsla, top: bool) -> Div {
    let fade = div()
        .absolute()
        .left_0()
        .right_0()
        .h(px(if top { 8. } else { 16. }))
        .bg(linear_gradient(
            if top { 180. } else { 0. },
            linear_color_stop(background, 0.),
            linear_color_stop(background.opacity(0.), 1.),
        ));
    if top { fade.top_0() } else { fade.bottom_0() }
}

/// A centered square crop of a thumbnail at twice the badge size, so every
/// badge fills the same square.
fn square_badge(png: &[u8]) -> Option<Vec<u8>> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let side = image.width().min(image.height());
    let square = image
        .crop_imm(
            (image.width() - side) / 2,
            (image.height() - side) / 2,
            side,
            side,
        )
        .resize_exact(52, 52, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    square
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

fn human_bytes(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KB", bytes as f64 / 1024.),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, ClipboardItem, Entity, Modifiers, MouseButton,
        MouseDownEvent, MouseUpEvent, Point, TestAppContext, VisualTestContext, WindowBounds,
        WindowOptions, point, px,
    };
    use yoink_clipboard as clipboard;
    use yoink_core::HistoryStore;

    use super::{Message, Yoink, bind_keys, window_size};
    use crate::ipc::Request;
    use crate::theme::ThemeChoice;
    use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode};

    async fn open(
        store: Arc<Mutex<HistoryStore>>,
        clipboard: mpsc::Sender<clipboard::Write>,
        theme_file: PathBuf,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<Yoink>) {
        let (x11, _) = mpsc::channel();
        let opened = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    window_size(),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Yoink::new(store, clipboard, x11, theme_file, true, window, cx))
            })
        });
        opened.await.unwrap()
    }

    #[gpui_kit::test]
    async fn search_copy_and_delete(cx: &mut TestAppContext) {
        let store = Arc::new(Mutex::new(HistoryStore::open_in_memory().unwrap()));
        {
            let mut store = store.lock().unwrap();
            store.record_text("git status\t--short", 1_000).unwrap();
            store.record_text("Café notes for Friday", 2_000).unwrap();
            store.record_text("#ff9900", 3_000).unwrap();
        }
        // Stands in for the X11 clipboard: records each write and confirms it.
        let (clipboard_tx, clipboard_rx) = mpsc::channel::<clipboard::Write>();
        let (copied_tx, copied) = mpsc::channel();
        std::thread::spawn(move || {
            for write in clipboard_rx {
                if let clipboard::Content::Text(text) = write.content {
                    copied_tx.send(text).unwrap();
                }
                write.reply.send(Ok(())).unwrap();
            }
        });

        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_keys(cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let theme_file = dir.path().join("theme");
        let (window, view) = open(store.clone(), clipboard_tx, theme_file, cx).await;
        let titles = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| {
                view.rows
                    .iter()
                    .map(|row| row.title.to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            titles(cx),
            ["#ff9900", "Café notes for Friday", "git status --short"]
        );

        cx.simulate_input(window, "cafe");
        assert_eq!(titles(cx), ["Café notes for Friday"]);

        cx.simulate_keystrokes(window, "ctrl-enter");
        cx.run_until_parked();
        assert_eq!(
            copied.recv_timeout(Duration::from_secs(5)).unwrap(),
            "Café notes for Friday"
        );
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.shown, "Ctrl+Enter keeps the window open");
            assert_eq!(view.search.read(cx).value(), "cafe");
        });

        cx.simulate_keystrokes(window, "enter");
        cx.run_until_parked();
        assert_eq!(
            copied.recv_timeout(Duration::from_secs(5)).unwrap(),
            "Café notes for Friday"
        );
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(!view.shown, "a copy hides the window");
            assert_eq!(view.search.read(cx).value(), "", "a copy clears the search");
        });

        let show = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.handle(Message::Request(Request::Show), window, cx)
                })
            })
            .unwrap()
        };
        let double_click_first_row = |cx: &mut TestAppContext, control: bool| {
            let mut cx = VisualTestContext::from_window(window, cx);
            let position = point(px(100.), px(100.));
            let modifiers = Modifiers {
                control,
                ..Default::default()
            };
            cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 2,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count: 2,
            });
        };
        show(cx);
        double_click_first_row(cx, true);
        assert_eq!(
            copied.recv_timeout(Duration::from_secs(5)).unwrap(),
            "#ff9900"
        );
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |view, _| view.shown),
            "Ctrl+double-click keeps the window open"
        );
        double_click_first_row(cx, false);
        assert_eq!(
            copied.recv_timeout(Duration::from_secs(5)).unwrap(),
            "#ff9900"
        );
        cx.run_until_parked();
        assert!(
            !view.read_with(cx, |view, _| view.shown),
            "a double-click hides the window"
        );

        show(cx);
        cx.simulate_keystrokes(window, "down shift-delete");
        assert_eq!(titles(cx), ["#ff9900", "git status --short"]);
        assert_eq!(store.lock().unwrap().len().unwrap(), 2);

        cx.write_to_clipboard(ClipboardItem::new_string("git status\t--short\n".into()));
        cx.simulate_keystrokes(window, "ctrl-v");
        assert_eq!(
            titles(cx),
            ["git status --short"],
            "a pasted line matches with its tab and without its line break"
        );
        cx.simulate_keystrokes(window, "escape");

        let confirming =
            |cx: &mut TestAppContext| view.read_with(cx, |view, _| view.confirming_clear);
        cx.simulate_keystrokes(window, "ctrl-shift-delete");
        assert!(confirming(cx));
        // A search would make the count describe only the matches.
        cx.simulate_input(window, "git");
        assert!(!confirming(cx), "typing cancels a pending clear");
        cx.simulate_keystrokes(window, "escape ctrl-shift-delete enter");
        assert!(confirming(cx), "plain Enter does not delete everything");
        assert_eq!(store.lock().unwrap().len().unwrap(), 2);
        cx.simulate_keystrokes(window, "shift-enter");
        assert!(store.lock().unwrap().is_empty().unwrap());
        assert!(titles(cx).is_empty());
    }

    #[gpui_kit::test]
    async fn theme_button_cycles_and_the_choice_survives_a_restart(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let theme_file = dir.path().join("theme");
        cx.update(|cx| {
            gpui_kit::init(cx);
            bind_keys(cx);
        });
        let start = async |cx: &mut TestAppContext| {
            let store = Arc::new(Mutex::new(HistoryStore::open_in_memory().unwrap()));
            open(store, mpsc::channel().0, theme_file.clone(), cx).await
        };
        let theme = |view: &Entity<Yoink>, cx: &mut TestAppContext| {
            view.read_with(cx, |view, cx| (view.theme, cx.theme().mode))
        };
        // With no history the button is the last thing in the footer.
        let click = |window, cx: &mut TestAppContext| {
            VisualTestContext::from_window(window, cx)
                .simulate_click(point(px(890.), px(516.)), Modifiers::default());
        };

        // The test desktop is always light.
        let (window, view) = start(cx).await;
        assert_eq!(theme(&view, cx), (ThemeChoice::System, ThemeMode::Light));
        click(window, cx);
        assert_eq!(theme(&view, cx), (ThemeChoice::Light, ThemeMode::Light));
        click(window, cx);
        assert_eq!(theme(&view, cx), (ThemeChoice::Dark, ThemeMode::Dark));
        cx.simulate_input(window, "a");
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.search.read(cx).value(),
                "a",
                "typing after a click still searches"
            );
        });

        cx.update(|cx| Theme::change(ThemeMode::Light, None, cx));
        let (window, view) = start(cx).await;
        assert_eq!(theme(&view, cx), (ThemeChoice::Dark, ThemeMode::Dark));
        click(window, cx);
        assert_eq!(theme(&view, cx), (ThemeChoice::System, ThemeMode::Light));

        let (_, view) = start(cx).await;
        assert_eq!(theme(&view, cx), (ThemeChoice::System, ThemeMode::Light));
        std::fs::write(&theme_file, "purple").unwrap();
        let (_, view) = start(cx).await;
        assert_eq!(theme(&view, cx), (ThemeChoice::System, ThemeMode::Light));
    }
}
