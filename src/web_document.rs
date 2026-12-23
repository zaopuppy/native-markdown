//! Safe, offline HTML projection. It never mutates the Markdown source or exposes a filesystem URL.
use crate::appearance::Appearance;
use pulldown_cmark::{html, Event, Options, Parser, Tag};
use std::{
    borrow::Cow,
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

include!("../assets/web/embedded.rs");

pub const ORIGIN: &str = "http://reader.localhost";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self'; font-src 'self'; connect-src 'self'; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none'";
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Default)]
pub struct Resources {
    pub appearance: Appearance,
    pub dialect: crate::markdown::Dialect,
    pub preserve_line_breaks: bool,
    generation: u64,
    document: Option<PathBuf>,
    images: HashMap<String, PathBuf>,
    links: HashMap<String, PathBuf>,
    html: String,
}

impl Resources {
    pub fn new(appearance: Appearance) -> Self {
        Self {
            appearance,
            ..Self::default()
        }
    }

    pub fn render(&mut self, source: &str, document: Option<&Path>) -> String {
        self.generation = self.generation.wrapping_add(1);
        // Keep tokens only for resources referenced by consecutive snapshots of the same
        // document. Reused DOM keeps working; removed resources and old documents expire.
        let same_document = self.document.as_deref() == document;
        self.document = document.map(Path::to_path_buf);
        let mut image_tokens: HashMap<_, _> = std::mem::take(&mut self.images)
            .into_iter()
            .filter(|_| same_document)
            .map(|(uri, resource)| (resource, uri))
            .collect();
        let mut link_tokens: HashMap<_, _> = std::mem::take(&mut self.links)
            .into_iter()
            .filter(|_| same_document)
            .map(|(uri, path)| (path, uri))
            .collect();
        let root = document
            .and_then(Path::parent)
            .and_then(|p| p.canonicalize().ok());
        let mut options = self.dialect.options();
        options.insert(Options::ENABLE_MATH);
        let mut depth = 0usize;
        let events = Parser::new_ext(source, options).into_offset_iter()
            .flat_map(|(event, range)| {
                let top = depth == 0 && !matches!(event, Event::End(_));
                let heading = top && matches!(event, Event::Start(Tag::Heading { .. }));
                match &event {
                    Event::Start(_) => depth += 1,
                    Event::End(_) => depth = depth.saturating_sub(1),
                    _ => {}
                }
                let mut events = Vec::with_capacity(4);
                if heading {
                    events.push(Event::Html("</section><section class=\"reading-section\">".into()));
                }
                if top { events.push(Event::Html(format!("<div class=\"source-block\" data-source-start=\"{}\" data-source-end=\"{}\">", range.start, range.end).into())); }
                events.push(event);
                if depth == 0 {
                    events.push(Event::Html("</div>".into()));
                }
                events
            })
            .map(|event| match event {
                Event::Start(Tag::Link {
                    link_type,
                    dest_url,
                    title,
                    id,
                }) if !dest_url.starts_with('#') => {
                    let destination = local_reference(root.as_deref(), &dest_url)
                        .map(|path| {
                            let uri = link_tokens.entry(path.clone()).or_insert_with(|| {
                                format!("/link/{}/{}", self.generation, self.links.len())
                            }).clone();
                            self.links.insert(uri.clone(), path);
                            uri
                        })
                        .unwrap_or_else(|| dest_url.to_string());
                    Event::Start(Tag::Link {
                        link_type,
                        dest_url: destination.into(),
                        title,
                        id,
                    })
                }
                Event::Start(Tag::Image {
                    link_type,
                    dest_url,
                    title,
                    id,
                }) => {
                    let uri = local_reference(root.as_deref(), &dest_url)
                        .and_then(|path| local_image(&path))
                        .map(|resource| {
                            let uri = image_tokens.entry(resource.clone()).or_insert_with(|| {
                                format!("/image/{}/{}", self.generation, self.images.len())
                            }).clone();
                            self.images
                                .insert(uri.clone(), resource);
                            uri
                        })
                        .unwrap_or_default();
                    Event::Start(Tag::Image {
                        link_type,
                        dest_url: uri.into(),
                        title,
                        id,
                    })
                }
                Event::SoftBreak if self.preserve_line_breaks => Event::HardBreak,
                Event::InlineMath(text) => Event::Html(
                    format!("<span class=\"math-inline\">{}</span>", escape(&text)).into(),
                ),
                Event::DisplayMath(text) => Event::Html(
                    format!("<div class=\"math-display\">{}</div>", escape(&text)).into(),
                ),
                Event::TaskListMarker(checked) => Event::Html(
                    if checked {
                        "<span class=\"task-marker\">☑</span> "
                    } else {
                        "<span class=\"task-marker\">☐</span> "
                    }
                    .into(),
                ),
                // Safe HTML tables and inline formatting pass through the sanitizer below. Raw HTML
                // images do not acquire filesystem access: only generated /image tokens are served.
                event => event,
            });
        let mut output = String::from("<section class=\"reading-section\">");
        html::push_html(&mut output, events);
        output.push_str("</section>");
        self.html = ammonia::Builder::default()
            .add_tags(&["section"])
            .add_tag_attributes("div", &["data-source-start", "data-source-end"])
            .add_tag_attributes("td", &["colspan", "rowspan"])
            .add_tag_attributes("th", &["colspan", "rowspan"])
            .add_generic_attributes(&["class", "style"])
            .url_schemes(["http", "https", "mailto"].into_iter().collect())
            .clean(&output)
            .to_string();
        self.html.clone()
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn link_target(&self, id: &str) -> Option<PathBuf> {
        self.links.get(id).cloned()
    }
}

// Resolve syntax only. Never probe linked files while rendering a document.
fn local_reference(root: Option<&Path>, reference: &str) -> Option<PathBuf> {
    let reference = reference.split(['?', '#']).next()?;
    let file_url = reference
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:///"));
    let reference = if file_url { &reference[8..] } else { reference };
    let value = percent_encoding::percent_decode_str(reference)
        .decode_utf8()
        .ok()?;
    if value.is_empty() || value.starts_with(['/', '\\']) || value.chars().any(char::is_control) {
        return None;
    }
    let path = PathBuf::from(value.replace('/', std::path::MAIN_SEPARATOR_STR));
    if path.is_absolute() {
        return (!value.get(2..)?.contains(':')).then_some(path);
    }
    if value.contains(':') || file_url {
        return None;
    }
    Some(root?.join(path))
}

pub fn resolve_link(path: &Path) -> Result<PathBuf, String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("无法打开链接 {}：{e}", path.display()))?;
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(std::path::Component::Prefix(p))
        if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return Err("仅支持本地磁盘文件".into());
    }
    if !path.is_file() {
        return Err("链接目标不是普通文件".into());
    }
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if crate::file_tree::is_markdown_path(&path)
        || matches!(
            extension.as_str(),
            "pdf"
                | "txt"
                | "csv"
                | "doc"
                | "docx"
                | "xls"
                | "xlsx"
                | "ppt"
                | "pptx"
                | "jpg"
                | "jpeg"
                | "png"
                | "gif"
                | "bmp"
                | "webp"
                | "svg"
                | "tif"
                | "tiff"
                | "mp3"
                | "wav"
                | "mp4"
                | "mov"
                | "mkv"
        )
    {
        Ok(path)
    } else {
        Err(format!("不支持打开此类型的文件：{}", path.display()))
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(windows)]
fn local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    };
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root is a live, null-terminated UTF-16 drive root.
    matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    )
}

fn local_image(path: &Path) -> Option<PathBuf> {
    image_type(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if !local_drive(path) {
            return None;
        }
        // Inspect from the drive down so a junction cannot redirect an automatic read to UNC.
        let mut current = PathBuf::new();
        for component in path.components() {
            current.push(component);
            if matches!(component, std::path::Component::Normal(_))
                && current.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT
                    != 0
            {
                return None;
            }
        }
    }
    let path = path.canonicalize().ok()?;
    image_type(&path)?;
    let meta = path.metadata().ok()?;
    (meta.is_file() && meta.len() <= MAX_IMAGE_BYTES).then_some(path)
}

fn image_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

pub fn respond(
    resources: &Arc<RwLock<Resources>>,
    path: &str,
) -> wry::http::Response<Cow<'static, [u8]>> {
    let (mime, body): (&str, Option<Cow<'static, [u8]>>) = match path {
        "/" => {
            let state = resources.read().unwrap();
            (
                "text/html; charset=utf-8",
                Some(Cow::Owned(
                    include_str!("../assets/web/index.html")
                        .replace(
                            "<!--APPEARANCE-->",
                            &state.appearance.reader_root_attributes(),
                        )
                        .replace("<!--DOCUMENT-->", &state.html)
                        .into_bytes(),
                )),
            )
        }
        "/document" => (
            "text/plain; charset=utf-8",
            Some(Cow::Owned(
                resources.read().unwrap().html.as_bytes().to_vec(),
            )),
        ),
        "/reader.js" => (
            "text/javascript",
            Some(Cow::Borrowed(include_bytes!("../assets/web/reader.js"))),
        ),
        "/reader.css" => (
            "text/css",
            Some(Cow::Borrowed(include_bytes!("../assets/web/reader.css"))),
        ),
        path if path.starts_with("/vendor/") => {
            let mime = if path.ends_with(".js") {
                "text/javascript"
            } else if path.ends_with(".css") {
                "text/css"
            } else {
                "font/woff2"
            };
            (mime, embedded_asset(&path[1..]).map(Cow::Borrowed))
        }
        _ => {
            let state = resources.read().unwrap();
            let image = state.images.get(path).and_then(|p| {
                // Recheck the registered target in case it was replaced since rendering.
                if local_image(p)? != *p {
                    return None;
                }
                let mut data = Vec::new();
                std::fs::File::open(p)
                    .ok()?
                    .take(MAX_IMAGE_BYTES + 1)
                    .read_to_end(&mut data)
                    .ok()?;
                if data.len() as u64 > MAX_IMAGE_BYTES {
                    return None;
                }
                Some((image_type(p)?, data))
            });
            match image {
                Some((mime, data)) => (mime, Some(Cow::Owned(data))),
                None => ("text/plain", None),
            }
        }
    };
    wry::http::Response::builder()
        .status(if body.is_some() { 200 } else { 404 })
        .header("Content-Type", mime)
        .header("Content-Security-Policy", CSP)
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "no-store")
        .body(body.unwrap_or(Cow::Borrowed(b"Not found")))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect_and_line_break_settings_change_the_actual_html() {
        let mut resources = Resources::default();
        let source =
            "1. aaa\n  -- bbb\n\n| A | B |\n| --- | --- |\n| x | y |\n\n- [x] Done\n\n~~removed~~";
        let github = resources.render(source, None);
        assert!(github.contains("aaa\n-- bbb"), "{github}");
        assert!(github.contains("<table>"));
        assert!(github.contains("task-marker"));
        assert!(github.contains("<del>removed</del>"));

        resources.preserve_line_breaks = true;
        let preserved = resources.render(source, None);
        assert!(preserved.contains("aaa<br>\n-- bbb"), "{preserved}");
        resources.dialect = crate::markdown::Dialect::CommonMark;
        let commonmark = resources.render(source, None);
        assert!(!commonmark.contains("<table>"));
        assert!(!commonmark.contains("task-marker"));
        assert!(commonmark.contains("~~removed~~"));
        assert!(commonmark.contains("aaa<br>\n-- bbb"));
        resources.dialect = crate::markdown::Dialect::GitHub;
        resources.preserve_line_breaks = false;
        assert_eq!(resources.render(source, None), github);
    }
    #[test]
    fn html_blocks_match_editor_utf8_source_ranges() {
        let source = "# 中文\n\nparagraph $x$\n\n- outer\n  - nested\n\n> quote\n\n---\n\n```mermaid\nflowchart LR\nA-->B\n```\n\n$$x^2$$\n\n<table><tr><td>safe</td></tr></table>\n";
        let blocks = crate::markdown::source_blocks(source);
        let html = Resources::default().render(source, None);
        assert_eq!(html.matches("class=\"source-block\"").count(), blocks.len());
        for block in blocks {
            assert!(source.is_char_boundary(block.start) && source.is_char_boundary(block.end));
            assert!(html.contains(&format!(
                "data-source-start=\"{}\" data-source-end=\"{}\"",
                block.start, block.end
            )));
        }
        assert!(html.contains("<table><tbody><tr><td>safe</td></tr></tbody></table>"));
        assert!(html.contains("<ul>\n<li>outer\n<ul>"));
    }

    #[test]
    fn untrusted_source_cannot_create_executable_markup_or_ipc() {
        let mut resources = Resources::default();
        let html = resources.render("# Safe\n\n<script>window.ipc.postMessage('save')</script>\n\n<img src=file:///secret onerror=alert(1)>\n\n[bad](javascript:alert(1))\n\n![bad](../secret.png)\n\n$E=mc^2$", None);
        assert!(!html.contains("<script"));
        assert!(!html.contains("onerror"));
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("file:"));
        assert!(html.contains("math-inline"));
        assert!(html.contains("<h1>Safe</h1>"));
        assert!(resources.images.is_empty());
    }
    #[test]
    fn stale_image_and_arbitrary_paths_are_not_served() {
        let resources = Arc::new(RwLock::new(Resources::default()));
        assert_eq!(respond(&resources, "/image/0/0").status(), 404);
        assert_eq!(respond(&resources, "/../../Cargo.toml").status(), 404);
        assert_eq!(
            respond(&resources, "/vendor/../../Cargo.toml").status(),
            404
        );
        assert_eq!(respond(&resources, "/").status(), 200);
    }

    #[test]
    fn links_resolve_on_click_and_parent_images_load() {
        let folder = tempfile::tempdir().unwrap();
        let docs = folder.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        let doc = docs.join("index.md");
        let other = folder.path().join("other file.md");
        let pdf = folder.path().join("note.PDF");
        let exe = folder.path().join("bad.exe");
        std::fs::write(&pdf, "").unwrap();
        std::fs::write(&exe, "").unwrap();
        std::fs::write(folder.path().join("outside.png"), "").unwrap();
        let mut resources = Resources::default();
        let html = resources.render(
            "[other](../other%20file.md#section) [note](../note.PDF) ![image](../outside.png)",
            Some(&doc),
        );
        assert!(html.contains("/link/1/0"));
        assert_eq!(resources.image_count(), 1);
        let target = resources.link_target("/link/1/0").unwrap();
        assert!(resolve_link(&target).is_err());
        std::fs::write(&other, "# Other").unwrap();
        assert_eq!(
            resolve_link(&target).unwrap(),
            other.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_link(&resources.link_target("/link/1/1").unwrap()).unwrap(),
            pdf.canonicalize().unwrap()
        );
        assert!(resolve_link(&exe).is_err());
        assert!(resolve_link(&docs).is_err());
        for invalid in [
            "//server/file.md",
            "file://server/file.md",
            "C:foo.md",
            "file.txt:stream.md",
            "https://example.org",
        ] {
            assert!(local_reference(Some(&docs), invalid).is_none());
        }
        #[cfg(windows)]
        for absolute in [
            other.to_str().unwrap().to_owned(),
            url::Url::from_file_path(&other).unwrap().to_string(),
        ] {
            assert_eq!(local_reference(None, &absolute).unwrap(), other);
        }
    }

    #[test]
    fn local_images_recheck_size_and_reject_network_and_unknown_types() {
        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().join("photo space.png");
        std::fs::write(&image, b"image").unwrap();
        std::fs::write(folder.path().join("bad.txt"), b"other").unwrap();
        let resources = Arc::new(RwLock::new(Resources::default()));
        let document = folder.path().join("doc.md");
        let html = resources.write().unwrap().render(
            "![ok](photo%20space.png) ![bad](bad.txt) ![net](https://example.org/a.png) ![unc](//server/share/a.png) ![unc](%5C%5Cserver%5Cshare%5Ca.png)",
            Some(&document),
        );
        assert_eq!(resources.read().unwrap().image_count(), 1);
        assert!(!html.contains("server"));
        assert!(!html.contains("example.org"));
        assert_eq!(respond(&resources, "/image/1/0").status(), 200);
        std::fs::File::create(&image)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES + 1)
            .unwrap();
        assert_eq!(respond(&resources, "/image/1/0").status(), 404);
        assert!(local_image(&image).is_none());
    }

    #[test]
    fn local_links_and_images_receive_generation_tokens() {
        let folder = tempfile::tempdir().unwrap();
        let document = folder.path().join("document.md");
        std::fs::write(&document, "# Document").unwrap();
        std::fs::write(folder.path().join("picture space.svg"), "<svg/>").unwrap();
        std::fs::write(folder.path().join("next.md"), "# Next").unwrap();
        std::fs::write(folder.path().join("secret.txt"), "secret").unwrap();
        let resources = Arc::new(RwLock::new(Resources::default()));
        let html = resources.write().unwrap().render("![local](picture%20space.svg) [next](next.md) ![escape](%2e%2e/secret.svg) ![secret](secret.txt)", Some(&document));
        assert!(html.contains("/image/1/0"));
        assert!(html.contains("/link/1/0"));
        assert_eq!(resources.read().unwrap().image_count(), 1);
        assert_eq!(respond(&resources, "/image/1/0").status(), 200);
        assert!(resources.read().unwrap().link_target("/link/1/0").is_some());
        let updated = resources.write().unwrap().render(
            "Inserted paragraph.\n\n![local](picture%20space.svg) [next](next.md)",
            Some(&document),
        );
        assert!(updated.contains("/image/1/0"));
        assert!(updated.contains("/link/1/0"));
        assert_eq!(respond(&resources, "/image/1/0").status(), 200);
        resources
            .write()
            .unwrap()
            .render("# Different document", Some(&document));
        assert_eq!(respond(&resources, "/image/1/0").status(), 404);
        assert!(resources.read().unwrap().link_target("/link/1/0").is_none());
        let reopened = resources.write().unwrap().render(
            "![local](picture%20space.svg) [next](next.md)",
            Some(&document),
        );
        assert!(
            !reopened.contains("/image/1/0"),
            "removed tokens must not revive"
        );
        assert!(!reopened.contains("/link/1/0"));
        let other_document = folder.path().join("other.md");
        let switched = resources.write().unwrap().render(
            "![local](picture%20space.svg) [next](next.md)",
            Some(&other_document),
        );
        assert!(
            !switched.contains("/image/4/0"),
            "document switches must expire tokens"
        );
        assert_eq!(respond(&resources, "/image/4/0").status(), 404);
    }

    #[test]
    fn safe_html_table_spans_survive_but_active_content_does_not() {
        let html = Resources::default().render("<table><tr><td colspan=\"2\" onclick=\"alert(1)\">Merged</td></tr></table>\n<iframe src=\"file:///secret\"></iframe>", None);
        assert!(html.contains("colspan=\"2\""));
        assert!(html.contains("Merged"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("iframe"));
    }

    #[test]
    fn inline_styles_survive_without_executable_html() {
        let html = Resources::default().render(
            "<span style=\"color: red; --label: 'MixedCase'; letter-spacing: 2px\" onclick=\"alert(1)\">xxx</span>",
            None,
        );
        assert!(
            html.contains("style=\"color: red; --label: 'MixedCase'; letter-spacing: 2px\""),
            "{html}"
        );
        assert!(!html.contains("onclick"));
    }

    #[test]
    fn task_states_survive_without_allowing_document_form_controls() {
        let html = Resources::default().render("- [x] Complete\n- [ ] Pending", None);
        assert!(html.contains('☑'));
        assert!(html.contains('☐'));
        assert!(!html.contains("<input"));
    }
}
