use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use gpui::{
    div, prelude::*, px, rgb, AppContext, Context, Entity, EventEmitter, Focusable, Render,
    ScrollHandle, Subscription, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    Selectable, Sizable, StyledExt,
};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::{appearance::Palette, file_tree};

const MAX_DEPTH: usize = 10;
const MAX_ENTRIES: usize = 10_000;
const MAX_FILES: usize = 5_000;
const MAX_TIME: Duration = Duration::from_secs(10);
const DISPLAY_LIMIT: usize = 100;
const MAX_IGNORE_BYTES: usize = 64 * 1024;
const MAX_TOTAL_IGNORE_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct CachedScan {
    files: Vec<Candidate>,
    message: String,
    needs_scan: bool,
}

struct IgnoreReader {
    remaining: usize,
    issues: usize,
}

impl IgnoreReader {
    fn load(
        &mut self,
        directory: &Path,
        cancel: &AtomicBool,
        started: Instant,
    ) -> Option<Gitignore> {
        if cancel.load(Ordering::Acquire) || started.elapsed() >= MAX_TIME {
            return None;
        }
        if self.remaining == 0 {
            self.issues += 1;
            return None;
        }
        let path = directory.join(".gitignore");
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                self.issues += 1;
                return None;
            }
        };
        if cancel.load(Ordering::Acquire) || started.elapsed() >= MAX_TIME {
            return None;
        }
        let limit = self.remaining.min(MAX_IGNORE_BYTES);
        let mut bytes = Vec::new();
        let result = file.take((limit + 1) as u64).read_to_end(&mut bytes);
        self.remaining = self.remaining.saturating_sub(bytes.len());
        if result.is_err() || bytes.len() > limit {
            self.issues += 1;
            return None;
        }
        let Ok(content) = std::str::from_utf8(&bytes) else {
            self.issues += 1;
            return None;
        };
        let mut builder = GitignoreBuilder::new(directory);
        for line in content.trim_start_matches('\u{feff}').lines() {
            if cancel.load(Ordering::Acquire) || started.elapsed() >= MAX_TIME {
                return None;
            }
            if builder.add_line(Some(path.clone()), line).is_err() {
                self.issues += 1;
            }
        }
        if cancel.load(Ordering::Acquire) || started.elapsed() >= MAX_TIME {
            return None;
        }
        match builder.build() {
            Ok(rules) => Some(rules),
            Err(_) => {
                self.issues += 1;
                None
            }
        }
    }
}

fn gitignored(rules: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    rules
        .iter()
        .rev()
        .find_map(|rules| {
            let matched = rules.matched(path, is_dir);
            if matched.is_none() {
                None
            } else {
                Some(matched.is_ignore())
            }
        })
        .unwrap_or(false)
}

pub fn native_handle(window: &Window) -> usize {
    #[cfg(windows)]
    {
        use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                return handle.hwnd.get() as usize;
            }
        }
    }
    let _ = window;
    0
}

pub fn position_window(window: &Window, owner: usize, attach: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::RECT,
            UI::WindowsAndMessaging::{
                GetWindowRect, SetWindowLongPtrW, SetWindowPos, GWLP_HWNDPARENT, SWP_NOACTIVATE,
                SWP_NOSIZE, SWP_NOZORDER,
            },
        };
        let handle = native_handle(window);
        if handle == 0 || owner == 0 {
            return;
        }
        unsafe {
            if attach {
                SetWindowLongPtrW(handle as _, GWLP_HWNDPARENT, owner as isize);
            }
            let mut parent: RECT = std::mem::zeroed();
            let mut picker: RECT = std::mem::zeroed();
            if GetWindowRect(owner as _, &mut parent) != 0
                && GetWindowRect(handle as _, &mut picker) != 0
            {
                SetWindowPos(
                    handle as _,
                    std::ptr::null_mut(),
                    parent.left + (parent.right - parent.left - picker.right + picker.left) / 2,
                    parent.top + (parent.bottom - parent.top - picker.bottom + picker.top) / 2,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    let _ = (window, owner, attach);
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub path: PathBuf,
    relative: String,
    name: String,
}

impl Candidate {
    fn new(path: PathBuf, root: &Path) -> Self {
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Self {
            path,
            relative,
            name,
        }
    }
}

#[derive(Default)]
struct ScanState {
    root: Option<PathBuf>,
    files: Vec<Candidate>,
    generation: u64,
    revision: u64,
    needs_scan: bool,
    running: bool,
    started: Option<Instant>,
    message: String,
    cancel: Arc<AtomicBool>,
    include_ignored: bool,
    default_cache: Option<CachedScan>,
}

#[derive(Clone, Default)]
pub struct Index(Arc<Mutex<ScanState>>);

impl Index {
    pub fn invalidate(&self, root: Option<PathBuf>) {
        let mut state = self.0.lock().unwrap();
        state.cancel.store(true, Ordering::Release);
        state.root = root;
        state.files.clear();
        state.generation += 1;
        state.revision += 1;
        state.needs_scan = true;
        state.message.clear();
        state.default_cache = None;
    }

    fn set_include_ignored(&self, include: bool) {
        let mut state = self.0.lock().unwrap();
        if state.include_ignored == include {
            return;
        }
        state.cancel.store(true, Ordering::Release);
        state.generation += 1;
        state.revision += 1;
        if include {
            let mut cached = CachedScan {
                files: std::mem::take(&mut state.files),
                message: std::mem::take(&mut state.message),
                needs_scan: state.needs_scan,
            };
            if state.running && !cached.needs_scan {
                cached
                    .message
                    .push_str(" Scan cancelled · 扫描已取消，结果不完整。刷新目录可重扫");
            }
            state.default_cache = Some(cached);
            state.needs_scan = true;
        } else {
            let cached = state.default_cache.take().unwrap_or(CachedScan {
                needs_scan: true,
                ..Default::default()
            });
            state.files = cached.files;
            state.message = cached.message;
            state.needs_scan = cached.needs_scan;
        }
        state.include_ignored = include;
    }

    pub fn cancel(&self) {
        let state = self.0.lock().unwrap();
        state.cancel.store(true, Ordering::Release);
    }

    pub fn status(&self) -> Option<&'static str> {
        let state = self.0.lock().unwrap();
        if !state.running {
            return None;
        }
        if state.cancel.load(Ordering::Acquire) {
            Some("Stopping file scan · 正在停止文件扫描")
        } else if state
            .started
            .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
        {
            Some("Scanning Markdown files · 正在扫描文件")
        } else {
            None
        }
    }

    pub fn ensure_scan(&self) {
        let mut state = self.0.lock().unwrap();
        if state.running || !state.needs_scan {
            return;
        }
        let Some(root) = state.root.clone() else {
            return;
        };
        state.needs_scan = false;
        state.running = true;
        state.started = Some(Instant::now());
        state.cancel = Arc::new(AtomicBool::new(false));
        let cancel = state.cancel.clone();
        let generation = state.generation;
        let include_ignored = state.include_ignored;
        let index = self.clone();
        std::thread::spawn(move || {
            let message = scan(&root, &cancel, include_ignored, |batch| {
                let mut state = index.0.lock().unwrap();
                if state.generation == generation {
                    state.files.extend(batch);
                    state.revision += 1;
                }
            });
            let mut state = index.0.lock().unwrap();
            state.running = false;
            if state.generation == generation {
                state.message = message;
                state.revision += 1;
            }
        });
    }
}

fn scan(
    root: &Path,
    cancel: &AtomicBool,
    include_ignored: bool,
    mut publish: impl FnMut(Vec<Candidate>),
) -> String {
    let started = Instant::now();
    let mut ignore_reader = IgnoreReader {
        remaining: MAX_TOTAL_IGNORE_BYTES,
        issues: 0,
    };
    let mut parent_rules = Vec::new();
    if !include_ignored {
        let parents: Vec<_> = root.ancestors().skip(1).take(64).collect();
        for parent in parents.into_iter().rev() {
            if let Some(rules) = ignore_reader.load(parent, cancel, started) {
                parent_rules.push(rules);
            }
        }
    }
    let mut stack = vec![(root.to_path_buf(), 0, parent_rules)];
    let mut entries = 0;
    let mut files = 0;
    let mut skipped = 0;
    let mut depth_skipped = 0;
    let mut batch = Vec::new();
    let mut last_publish = Instant::now();
    let reason = 'scan: loop {
        if cancel.load(Ordering::Acquire) {
            break "Scan cancelled · 扫描已取消";
        }
        if started.elapsed() >= MAX_TIME {
            break "10 second limit · 达到 10 秒扫描时限";
        }
        let Some((path, depth, mut rules)) = stack.pop() else {
            break "";
        };
        if cancel.load(Ordering::Acquire) {
            break "Scan cancelled · 扫描已取消";
        }
        if !include_ignored {
            if let Some(local) = ignore_reader.load(&path, cancel, started) {
                rules.push(local);
            }
        }
        if cancel.load(Ordering::Acquire) {
            break "Scan cancelled · 扫描已取消";
        }
        if started.elapsed() >= MAX_TIME {
            break "10 second limit · 达到 10 秒扫描时限";
        }
        let mut directory = match fs::read_dir(&path) {
            Ok(directory) => directory,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        loop {
            if cancel.load(Ordering::Acquire) {
                break 'scan "Scan cancelled · 扫描已取消";
            }
            if started.elapsed() >= MAX_TIME {
                break 'scan "10 second limit · 达到 10 秒扫描时限";
            }
            if entries >= MAX_ENTRIES {
                break 'scan "10,000 entry limit · 达到 1 万条目上限";
            }
            let Some(item) = directory.next() else {
                break;
            };
            entries += 1;
            let item = match item {
                Ok(item) => item,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if cancel.load(Ordering::Acquire) {
                break 'scan "Scan cancelled · 扫描已取消";
            }
            let path = item.path();
            let name = item.file_name().to_string_lossy().into_owned();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if file_tree::is_hidden(&name, &metadata)
                || (!include_ignored && file_tree::is_common_heavy_directory(&name, &metadata))
                || file_tree::is_reparse_or_symlink(&metadata)
            {
                continue;
            }
            if !include_ignored && gitignored(&rules, &path, metadata.is_dir()) {
                continue;
            }
            if metadata.is_dir() {
                if depth >= MAX_DEPTH {
                    depth_skipped += 1;
                    continue;
                }
                stack.push((path, depth + 1, rules.clone()));
            } else if metadata.is_file() && file_tree::is_markdown_path(&path) {
                batch.push(Candidate::new(path, root));
                files += 1;
                if files >= MAX_FILES {
                    break 'scan "5,000 Markdown limit · 达到 5,000 个候选上限";
                }
            }
            if !batch.is_empty()
                && (batch.len() >= 64 || last_publish.elapsed() >= Duration::from_millis(200))
            {
                publish(std::mem::take(&mut batch));
                last_publish = Instant::now();
            }
        }
    };
    if !batch.is_empty() {
        publish(batch);
    }
    let mut message = reason.to_owned();
    if !reason.is_empty() {
        message.push_str("; partial results · 结果不完整。刷新目录可重扫");
    }
    if skipped > 0 {
        message.push_str(&format!(
            " Skipped {skipped} unreadable entries · 部分路径无法读取"
        ));
    }
    if depth_skipped > 0 {
        message.push_str(&format!(
            " Skipped {depth_skipped} directories deeper than 10 levels · 已跳过 {depth_skipped} 个超过 10 层的目录，结果不完整"
        ));
    }
    if ignore_reader.issues > 0 {
        message.push_str(" Some .gitignore rules could not be loaded (64 KiB/file, 1 MiB/scan) · 部分忽略规则无法读取、无效或超过上限");
    }
    message
}

fn match_score(text: &str, query: &str) -> Option<usize> {
    if text == query {
        return Some(0);
    }
    if let Some(offset) = text.find(query) {
        return Some(10 + offset);
    }
    let mut query_chars = query.chars();
    let mut next = query_chars.next()?;
    let mut first = None;
    for (position, character) in text.chars().enumerate() {
        if character == next {
            let start = *first.get_or_insert(position);
            match query_chars.next() {
                Some(character) => next = character,
                None => return Some(1000 + start + position - start),
            }
        }
    }
    None
}

fn ranked(files: &[Candidate], query: &str, recent: &[PathBuf]) -> Vec<usize> {
    let query = query.trim().to_lowercase().replace('\\', "/");
    let mut matches: Vec<_> = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let score = if query.is_empty() {
                recent
                    .iter()
                    .position(|path| path == &file.path)
                    .unwrap_or(recent.len())
            } else {
                match_score(&file.name.to_lowercase(), &query).or_else(|| {
                    match_score(&file.relative.to_lowercase(), &query).map(|score| score + 10_000)
                })?
            };
            Some((score, file.relative.to_lowercase(), index))
        })
        .collect();
    matches.sort_unstable();
    matches.into_iter().map(|(_, _, index)| index).collect()
}

pub enum PickerEvent {
    Open(PathBuf),
    ChooseFolder,
    Cancel,
    Blur,
}

pub struct FilePicker {
    index: Index,
    input: Entity<InputState>,
    palette: Palette,
    recent: Vec<PathBuf>,
    files: Vec<Candidate>,
    rows: Vec<usize>,
    total_matches: usize,
    selected: usize,
    locked: bool,
    query: String,
    applied_query: String,
    changed: Instant,
    revision: u64,
    scroll: ScrollHandle,
    generation: u64,
    closed: bool,
    was_active: bool,
    _subscription: Subscription,
    _activation: Subscription,
}

impl EventEmitter<PickerEvent> for FilePicker {}

impl FilePicker {
    pub fn new(
        index: Index,
        palette: Palette,
        recent: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        index.set_include_ignored(false);
        window.set_window_title("Quick open · 快速打开");
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search filename or path · 搜索文件名或路径")
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscription =
            cx.subscribe(&input, |this: &mut Self, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.query = input.read(cx).value().to_string();
                    this.changed = Instant::now();
                    cx.notify();
                }
            });
        let activation = cx.observe_window_activation(window, |this: &mut Self, window, cx| {
            if window.is_window_active() {
                this.was_active = true;
            } else if this.was_active && !this.closed {
                this.dismiss(PickerEvent::Blur, cx);
                window.remove_window();
            }
        });
        let picker = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let mut previous_status = None;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    if cx
                        .update(|_, cx| {
                            picker.update(cx, |this, cx| {
                                this.index.ensure_scan();
                                let status = this.index.status();
                                let revision = this.index.0.lock().unwrap().revision;
                                if revision != this.revision
                                    || status != previous_status
                                    || (this.query != this.applied_query
                                        && this.changed.elapsed() >= Duration::from_millis(200))
                                {
                                    cx.notify();
                                }
                                previous_status = status;
                            })
                        })
                        .ok()
                        .and_then(Result::ok)
                        .is_none()
                    {
                        break;
                    }
                }
            })
            .detach();
        Self {
            index,
            input,
            palette,
            recent,
            files: Vec::new(),
            rows: Vec::new(),
            total_matches: 0,
            selected: 0,
            locked: false,
            query: String::new(),
            applied_query: String::new(),
            changed: Instant::now(),
            revision: u64::MAX,
            generation: u64::MAX,
            scroll: ScrollHandle::new(),
            closed: false,
            was_active: window.is_window_active(),
            _subscription: subscription,
            _activation: activation,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.activate_window();
        self.input.read(cx).focus_handle(cx).focus(window, cx);
    }

    pub fn dismiss(&mut self, event: PickerEvent, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.index.cancel();
        self.index.set_include_ignored(false);
        cx.emit(event);
    }

    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_results(true);
        if let Some(path) = self
            .rows
            .get(self.selected)
            .map(|index| self.files[*index].path.clone())
        {
            self.dismiss(PickerEvent::Open(path), cx);
            window.remove_window();
        }
    }

    fn update_results(&mut self, immediate: bool) {
        self.index.ensure_scan();
        let state = self.index.0.lock().unwrap();
        let query_changed = self.query != self.applied_query
            && (immediate || self.changed.elapsed() >= Duration::from_millis(200));
        if self.revision == state.revision && !query_changed {
            return;
        }
        if self.generation != state.generation {
            self.generation = state.generation;
            self.rows.clear();
            self.locked = false;
            self.selected = 0;
        }
        self.files = state.files.clone();
        self.revision = state.revision;
        drop(state);
        if query_changed {
            self.applied_query = self.query.clone();
            self.locked = false;
            self.selected = 0;
            self.scroll.scroll_to_item(0);
        }
        let matches = ranked(&self.files, &self.applied_query, &self.recent);
        self.total_matches = matches.len();
        if self.locked {
            let mut rows = std::mem::take(&mut self.rows);
            rows.retain(|index| matches.contains(index));
            for index in matches {
                if rows.len() >= DISPLAY_LIMIT {
                    break;
                }
                if !rows.contains(&index) {
                    rows.push(index);
                }
            }
            self.rows = rows;
        } else {
            self.rows = matches.into_iter().take(DISPLAY_LIMIT).collect();
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }
}

impl Render for FilePicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_results(false);
        let state = self.index.0.lock().unwrap();
        let no_root = state.root.is_none();
        let root_label = state
            .root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let scanning = state.running;
        let include_ignored = state.include_ignored;
        let message = if !state.message.is_empty() {
            state.message.clone()
        } else if scanning
            && state
                .started
                .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
        {
            "Scanning Markdown files · 正在扫描文件…".to_owned()
        } else if no_root {
            "Choose a folder to search · 请先选择文件夹".to_owned()
        } else if !scanning && self.rows.is_empty() {
            "No matching Markdown files · 无匹配文件".to_owned()
        } else {
            String::new()
        };
        drop(state);
        let palette = self.palette;
        div()
            .size_full()
            .v_flex()
            .bg(rgb(palette.surface))
            .text_color(rgb(palette.text))
            .track_focus(&self.input.read(cx).focus_handle(cx))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                let handled = match key.key.as_str() {
                    "escape" => {
                        this.dismiss(PickerEvent::Cancel, cx);
                        window.remove_window();
                        true
                    }
                    "p" if key.modifiers.control => {
                        this.focus(window, cx);
                        true
                    }
                    "up" | "down" => {
                        this.update_results(true);
                        this.locked = true;
                        if key.key == "up" {
                            this.selected = this.selected.saturating_sub(1);
                        } else {
                            this.selected =
                                (this.selected + 1).min(this.rows.len().saturating_sub(1));
                        }
                        this.scroll.scroll_to_item(this.selected);
                        cx.notify();
                        true
                    }
                    "enter" => {
                        this.choose(window, cx);
                        true
                    }
                    _ => false,
                };
                if handled {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .p_3()
                    .v_flex()
                    .gap_2()
                    .child(Input::new(&self.input))
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(rgb(palette.muted))
                                    .truncate()
                                    .child(root_label),
                            )
                            .child(
                                Button::new("picker-include-ignored")
                                    .label("包含忽略目录")
                                    .small()
                                    .ghost()
                                    .selected(include_ignored)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.index.set_include_ignored(!include_ignored);
                                        this.update_results(true);
                                        this.input.update(cx, |input, cx| input.focus(window, cx));
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("file-picker-results")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(self.rows.iter().enumerate().map(|(row, index)| {
                        let file = &self.files[*index];
                        let path = file.path.clone();
                        div()
                            .id(("file-picker-row", row))
                            .px_3()
                            .h(px(28.0))
                            .flex_none()
                            .h_flex()
                            .items_center()
                            .gap_3()
                            .overflow_hidden()
                            .cursor_pointer()
                            .bg(rgb(if row == self.selected {
                                palette.selection
                            } else {
                                palette.surface
                            }))
                            .hover(move |style| style.bg(rgb(palette.hover)))
                            .on_mouse_move(cx.listener(|this, _, _, _| {
                                this.locked = true;
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.dismiss(PickerEvent::Open(path.clone()), cx);
                                window.remove_window();
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(gpui::relative(0.55))
                                    .text_sm()
                                    .truncate()
                                    .child(file.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(rgb(palette.muted))
                                    .truncate()
                                    .child(file.relative.clone()),
                            )
                    })),
            )
            .when(no_root, |view| {
                view.child(
                    Button::new("picker-choose-folder")
                        .label("Choose folder · 选择文件夹")
                        .small()
                        .ghost()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss(PickerEvent::ChooseFolder, cx);
                            window.remove_window();
                        })),
                )
            })
            .child(
                div()
                    .h(px(82.0))
                    .flex_none()
                    .px_3()
                    .py_2()
                    .v_flex()
                    .gap_1()
                    .border_t_1()
                    .border_color(rgb(palette.border))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette.warning))
                            .child(message),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette.muted))
                            .child(format!(
                                "{} matches · showing {} · ↑ ↓ select · Enter open · Esc cancel{}",
                                self.total_matches,
                                self.rows.len(),
                                if self.total_matches > DISPLAY_LIMIT {
                                    " · 输入更多字符缩小范围"
                                } else {
                                    ""
                                }
                            )),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        fs::create_dir_all("tmp").unwrap();
        tempfile::tempdir_in("tmp").unwrap()
    }

    fn collect(root: &Path) -> (Vec<Candidate>, String) {
        let mut files = Vec::new();
        let message = scan(root, &AtomicBool::new(false), false, |batch| {
            files.extend(batch)
        });
        (files, message)
    }

    #[test]
    fn recursive_scan_filters_hidden_heavy_and_non_markdown_paths() {
        let directory = fixture();
        for folder in ["docs/deep", ".hidden", "node_modules"] {
            fs::create_dir_all(directory.path().join(folder)).unwrap();
        }
        for file in [
            "README.MD",
            "docs/deep/中文.markdown",
            "docs/notes.txt",
            ".hidden/secret.md",
            "node_modules/README.md",
        ] {
            fs::write(directory.path().join(file), "").unwrap();
        }
        let (files, message) = collect(directory.path());
        assert!(message.is_empty());
        assert_eq!(files.len(), 2);
        assert!(files
            .iter()
            .any(|file| file.relative == "docs/deep/中文.markdown"));
    }

    #[test]
    fn gitignore_prunes_directories_and_honors_nested_negation() {
        let directory = fixture();
        for folder in [
            "generated/deep",
            "docs",
            "sub/build",
            "build",
            "node_modules",
        ] {
            fs::create_dir_all(directory.path().join(folder)).unwrap();
        }
        fs::write(
            directory.path().join(".gitignore"),
            "generated/\n/build/\n*.markdown\n!keep.markdown\n",
        )
        .unwrap();
        fs::write(
            directory.path().join("docs/.gitignore"),
            "!nested.markdown\nprivate.md\n",
        )
        .unwrap();
        fs::write(directory.path().join("generated/.gitignore"), [0xff, 0xfe]).unwrap();
        for file in [
            "README.md",
            "keep.markdown",
            "skip.markdown",
            "docs/nested.markdown",
            "docs/private.md",
            "sub/build/visible.md",
            "build/excluded.md",
            "generated/deep/excluded.md",
            "node_modules/excluded.md",
        ] {
            fs::write(directory.path().join(file), "").unwrap();
        }
        let (files, message) = collect(directory.path());
        assert!(message.is_empty(), "{message}");
        let mut names: Vec<_> = files.into_iter().map(|file| file.relative).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "README.md",
                "docs/nested.markdown",
                "keep.markdown",
                "sub/build/visible.md"
            ]
        );
        let mut included = Vec::new();
        let message = scan(directory.path(), &AtomicBool::new(false), true, |batch| {
            included.extend(batch)
        });
        assert!(
            message.is_empty(),
            "temporary inclusion must not read ignored rules: {message}"
        );
        assert_eq!(included.len(), 9);
    }

    #[test]
    fn gitignore_from_parent_applies_when_opening_a_subfolder() {
        let directory = fixture();
        fs::create_dir_all(directory.path().join("docs/output")).unwrap();
        fs::write(directory.path().join(".gitignore"), "/docs/output/\n").unwrap();
        fs::write(directory.path().join("docs/visible.md"), "").unwrap();
        fs::write(directory.path().join("docs/output/excluded.md"), "").unwrap();
        let (files, message) = collect(&directory.path().join("docs"));
        assert!(message.is_empty(), "{message}");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "visible.md");
    }

    #[test]
    fn unreadable_or_oversized_gitignore_reports_rule_limits() {
        let directory = fixture();
        fs::write(
            directory.path().join(".gitignore"),
            vec![b'a'; MAX_IGNORE_BYTES + 1],
        )
        .unwrap();
        fs::write(directory.path().join("visible.md"), "").unwrap();
        let (files, message) = collect(directory.path());
        assert_eq!(files.len(), 1);
        assert!(message.contains("64 KiB/file"));
        let mut reader = IgnoreReader {
            remaining: 1,
            issues: 0,
        };
        assert!(reader
            .load(directory.path(), &AtomicBool::new(false), Instant::now())
            .is_none());
        assert_eq!(reader.remaining, 0);
        assert_eq!(reader.issues, 1);
    }

    #[test]
    fn cancellation_stops_enumeration_after_published_batch() {
        let directory = fixture();
        for number in 0..200 {
            fs::write(directory.path().join(format!("{number:03}.md")), "").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let mut collected = Vec::new();
        let message = scan(directory.path(), &cancel, false, |batch| {
            collected.extend(batch);
            cancel.store(true, Ordering::Release);
        });
        assert!(message.contains("cancelled"));
        assert!(collected.len() <= 64);
        assert!(!collected.is_empty());
        let mut calls = 0;
        scan(directory.path(), &cancel, false, |_| calls += 1);
        assert_eq!(calls, 0);
    }

    #[test]
    fn depth_limit_skips_deep_directories_without_losing_other_branches() {
        let directory = fixture();
        fs::write(directory.path().join("README.md"), "").unwrap();
        let mut expected = vec![directory.path().join("README.md")];
        for branch in ["first", "second"] {
            let mut path = directory.path().join(branch);
            fs::create_dir_all(&path).unwrap();
            let shallow = path.join("shallow.md");
            fs::write(&shallow, "").unwrap();
            expected.push(shallow);
            for _ in 1..MAX_DEPTH {
                path = path.join("nested");
            }
            let too_deep = path.join("deeper");
            fs::create_dir_all(&too_deep).unwrap();
            fs::write(too_deep.join("excluded.md"), "").unwrap();
            let boundary = path.join("boundary.md");
            fs::write(&boundary, "").unwrap();
            expected.push(boundary);
        }
        let (files, message) = collect(directory.path());
        let mut actual: Vec<_> = files.into_iter().map(|file| file.path).collect();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
        assert!(message.contains("Skipped 2 directories deeper than 10 levels"));
    }

    #[test]
    fn candidate_and_entry_limits_preserve_partial_results() {
        let directory = fixture();
        for number in 0..MAX_FILES + 1 {
            fs::write(directory.path().join(format!("{number:05}.md")), "").unwrap();
        }
        let (files, message) = collect(directory.path());
        assert_eq!(files.len(), MAX_FILES);
        assert!(message.contains("5,000 Markdown limit"));
        let directory = fixture();
        for number in 0..MAX_ENTRIES + 1 {
            fs::write(directory.path().join(format!("{number:05}.txt")), "").unwrap();
        }
        let (files, message) = collect(directory.path());
        assert!(files.is_empty());
        assert!(message.contains("10,000 entry limit"));
    }

    fn wait_for_scan(index: &Index) {
        let started = Instant::now();
        while index.0.lock().unwrap().running {
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cache_reused_until_explicit_invalidation() {
        let directory = fixture();
        fs::write(directory.path().join("one.md"), "").unwrap();
        let index = Index::default();
        index.invalidate(Some(directory.path().to_path_buf()));
        index.ensure_scan();
        wait_for_scan(&index);
        fs::write(directory.path().join("two.md"), "").unwrap();
        let revision = index.0.lock().unwrap().revision;
        index.cancel();
        index.ensure_scan();
        assert!(!index.0.lock().unwrap().running);
        assert_eq!(index.0.lock().unwrap().revision, revision);
        assert_eq!(index.0.lock().unwrap().files.len(), 1);
        index.invalidate(Some(directory.path().to_path_buf()));
        index.ensure_scan();
        wait_for_scan(&index);
        assert_eq!(index.0.lock().unwrap().files.len(), 2);
    }

    #[test]
    fn temporary_inclusion_restores_default_cache_without_rescanning() {
        let directory = fixture();
        fs::create_dir_all(directory.path().join("output")).unwrap();
        fs::write(directory.path().join(".gitignore"), "output/\n").unwrap();
        fs::write(directory.path().join("visible.md"), "").unwrap();
        fs::write(directory.path().join("output/ignored.md"), "").unwrap();
        let index = Index::default();
        index.invalidate(Some(directory.path().to_path_buf()));
        index.ensure_scan();
        wait_for_scan(&index);
        assert_eq!(index.0.lock().unwrap().files.len(), 1);
        index.set_include_ignored(true);
        index.ensure_scan();
        wait_for_scan(&index);
        assert_eq!(index.0.lock().unwrap().files.len(), 2);
        fs::write(directory.path().join("new.md"), "").unwrap();
        index.set_include_ignored(false);
        index.ensure_scan();
        {
            let state = index.0.lock().unwrap();
            assert!(!state.running);
            assert!(!state.include_ignored);
            assert_eq!(state.files.len(), 1);
            assert_eq!(state.files[0].name, "visible.md");
        }
        index.set_include_ignored(true);
        index.ensure_scan();
        wait_for_scan(&index);
        index.invalidate(Some(directory.path().to_path_buf()));
        index.set_include_ignored(false);
        index.ensure_scan();
        wait_for_scan(&index);
        assert_eq!(index.0.lock().unwrap().files.len(), 2);
    }

    #[test]
    fn slow_scan_and_pending_cancellation_have_distinct_status() {
        let index = Index::default();
        {
            let mut state = index.0.lock().unwrap();
            state.running = true;
            state.started = Some(Instant::now());
        }
        assert_eq!(index.status(), None);
        index.0.lock().unwrap().started = Some(Instant::now() - Duration::from_secs(2));
        assert!(index.status().unwrap().contains("Scanning"));
        index.cancel();
        assert!(index.status().unwrap().contains("Stopping"));
        index.0.lock().unwrap().running = false;
        assert_eq!(index.status(), None);
    }

    #[test]
    fn ranking_supports_fuzzy_paths_unicode_and_recent_order() {
        let root = Path::new("root");
        let files: Vec<_> = [
            "docs/README.md",
            "notes/readme-other.md",
            "安装/说明.markdown",
        ]
        .into_iter()
        .map(|path| Candidate::new(root.join(path), root))
        .collect();
        assert_eq!(ranked(&files, "README.md", &[]), [0, 1]);
        assert_eq!(ranked(&files, "rdm", &[]), [0, 1]);
        assert_eq!(ranked(&files, "docs\\read", &[]), [0]);
        assert_eq!(ranked(&files, "安说", &[]), [2]);
        assert_eq!(ranked(&files, "", &[files[2].path.clone()])[0], 2);
    }
}
