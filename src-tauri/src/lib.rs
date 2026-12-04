use comrak::{markdown_to_html, ComrakExtensionOptions, ComrakOptions};
use regex::{Captures, Regex};
use serde::Serialize;
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Serialize)]
struct CleanupResult {
    deleted_count: usize,
    used_files: Vec<String>,
    checked_files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileChangeStamp {
    exists: bool,
    modified: Option<SystemTime>,
    len: u64,
}

struct PollingWatcher {
    stop: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl PollingWatcher {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);

        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

struct WatcherState {
    watcher: Mutex<Option<PollingWatcher>>,
}

mod obsidian_syntax;
mod setup;

#[tauri::command]
async fn show_window(window: tauri::Window) {
    window.show().unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImageSizeSpec<'a> {
    width: Option<&'a str>,
    height: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EmbedOptions<'a> {
    width: Option<&'a str>,
    height: Option<&'a str>,
    pdf_hidden: bool,
}

fn escape_html_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn parse_image_size_spec(value: &str) -> Option<ImageSizeSpec<'_>> {
    fn parse_dimension(dimension: &str) -> Option<Option<&str>> {
        let dimension = dimension.trim();
        if dimension.is_empty() {
            Some(None)
        } else if dimension.chars().all(|ch| ch.is_ascii_digit()) {
            Some(Some(dimension))
        } else {
            None
        }
    }

    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((width, height)) = trimmed.split_once('x') {
        let width = parse_dimension(width)?;
        let height = parse_dimension(height)?;

        if width.is_none() && height.is_none() {
            None
        } else {
            Some(ImageSizeSpec { width, height })
        }
    } else {
        let width = parse_dimension(trimmed)?;
        width.map(|width| ImageSizeSpec {
            width: Some(width),
            height: None,
        })
    }
}

fn parse_embed_options(value: &str) -> Option<EmbedOptions<'_>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut parts: Vec<&str> = trimmed.split('|').map(str::trim).collect();
    let pdf_hidden = parts
        .last()
        .is_some_and(|part| part.eq_ignore_ascii_case("hidden"));

    if pdf_hidden {
        parts.pop();
    }

    let mut width = None;
    let mut height = None;

    if let Some(size_part) = parts.last().copied() {
        if let Some(size) = parse_image_size_spec(size_part) {
            width = size.width;
            height = size.height;
            parts.pop();
        }
    }

    if !parts.is_empty() || (width.is_none() && height.is_none() && !pdf_hidden) {
        return None;
    }

    Some(EmbedOptions {
        width,
        height,
        pdf_hidden,
    })
}

fn parse_markdown_alt_options(alt: &str) -> Option<(String, EmbedOptions<'_>)> {
    let mut parts: Vec<&str> = alt.split('|').collect();
    if parts.len() < 2 {
        return None;
    }

    let pdf_hidden = parts
        .last()
        .is_some_and(|part| part.trim().eq_ignore_ascii_case("hidden"));

    if pdf_hidden {
        parts.pop();
    }

    let mut width = None;
    let mut height = None;

    if let Some(size_part) = parts.last().copied() {
        if let Some(size) = parse_image_size_spec(size_part.trim()) {
            width = size.width;
            height = size.height;
            parts.pop();
        } else if !pdf_hidden {
            return None;
        }
    } else if !pdf_hidden {
        return None;
    }

    Some((
        parts.join("|"),
        EmbedOptions {
            width,
            height,
            pdf_hidden,
        },
    ))
}

fn build_image_tag(
    path: &str,
    alt: &str,
    options: Option<EmbedOptions<'_>>,
    sourcepos: &str,
) -> String {
    let mut attributes = vec![format!(
        r#"src="{}""#,
        escape_html_attr(&path.replace(' ', "%20"))
    )];

    if let Some(options) = options {
        if let Some(width) = options.width {
            attributes.push(format!(r#"width="{}""#, width));
        }

        if let Some(height) = options.height {
            attributes.push(format!(r#"height="{}""#, height));
        }

        if options.pdf_hidden {
            attributes.push(r#"data-pdf-hidden="true""#.to_string());
        }
    }

    attributes.push(format!(r#"alt="{}""#, escape_html_attr(alt)));

    attributes.push(format!(r#"data-sourcepos="{}""#, sourcepos));

    format!("<img {} />", attributes.join(" "))
}

fn read_file_change_stamp(path: &Path) -> FileChangeStamp {
    match fs::metadata(path) {
        Ok(metadata) => FileChangeStamp {
            exists: true,
            modified: metadata.modified().ok(),
            len: metadata.len(),
        },
        Err(_) => FileChangeStamp {
            exists: false,
            modified: None,
            len: 0,
        },
    }
}

fn replace_watcher(state: &WatcherState, next_watcher: Option<PollingWatcher>) {
    let previous = {
        let mut watcher_lock = state.watcher.lock().unwrap();
        watcher_lock.take()
    };

    if let Some(previous) = previous {
        previous.stop();
    }

    if let Some(next_watcher) = next_watcher {
        let mut watcher_lock = state.watcher.lock().unwrap();
        *watcher_lock = Some(next_watcher);
    }
}

fn spawn_polling_watcher(handle: AppHandle, path: String) -> PollingWatcher {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let watched_path = PathBuf::from(&path);
    let event_path = path;

    let join_handle = thread::spawn(move || {
        let mut previous = read_file_change_stamp(&watched_path);

        while !thread_stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(500));

            if thread_stop.load(Ordering::Relaxed) {
                break;
            }

            let current = read_file_change_stamp(&watched_path);
            if current != previous {
                previous = current;
                let _ = handle.emit("file-changed", event_path.clone());
            }
        }
    });

    PollingWatcher {
        stop,
        join_handle: Some(join_handle),
    }
}

/// Tracks line/column positions while scanning forward through `content`, producing
/// comrak-style 1-based `line:column` pairs (columns count bytes).
struct SourcePositionCursor<'a> {
    content: &'a str,
    offset: usize,
    line: usize,
    line_start: usize,
}

impl<'a> SourcePositionCursor<'a> {
    fn new(content: &'a str) -> Self {
        Self {
            content,
            offset: 0,
            line: 1,
            line_start: 0,
        }
    }

    /// `offset` must not be smaller than the previously requested offset.
    fn position(&mut self, offset: usize) -> (usize, usize) {
        for (index, byte) in self.content.as_bytes()[self.offset..offset]
            .iter()
            .enumerate()
        {
            if *byte == b'\n' {
                self.line += 1;
                self.line_start = self.offset + index + 1;
            }
        }
        self.offset = offset;
        (self.line, offset - self.line_start + 1)
    }
}

fn process_obsidian_embeds(content: &str) -> Cow<'_, str> {
    let re = Regex::new(r"!\[\[(.*?)\]\]").unwrap();
    let mut cursor = SourcePositionCursor::new(content);

    re.replace_all(content, |caps: &Captures| {
        // Inside tables Obsidian escapes the size separator: `![[image.png\|200]]`.
        let inner = caps[1].replace(r"\|", "|");
        let mut parts = inner.splitn(2, '|');
        let path = parts.next().unwrap_or("").trim();
        let options = parts.next().and_then(parse_embed_options);

        // Embeds are raw HTML to comrak, so record their source lines for scroll sync.
        let matched = caps.get(0).unwrap();
        let (start_line, start_column) = cursor.position(matched.start());
        let (end_line, end_column) = cursor.position(matched.end() - 1);
        let sourcepos = format!("{start_line}:{start_column}-{end_line}:{end_column}");

        build_image_tag(path, path, options, &sourcepos)
    })
}

fn process_markdown_image_sizes(html: &str) -> Cow<'_, str> {
    let image_re = Regex::new(r#"<img(?P<attrs>[^>]*?)(?:\s*/)?>"#).unwrap();
    let alt_re = Regex::new(r#"\salt="(?P<alt>[^"]*)""#).unwrap();

    image_re.replace_all(html, |caps: &Captures| {
        let full = caps.get(0).unwrap().as_str();
        let attrs = caps.name("attrs").unwrap().as_str();
        let attrs = attrs.trim_end();

        if attrs.contains(r#" width=""#) || attrs.contains(r#" height=""#) {
            return full.to_string();
        }

        let Some(alt_caps) = alt_re.captures(attrs) else {
            return full.to_string();
        };

        let alt = alt_caps.name("alt").unwrap().as_str();
        let Some((actual_alt, options)) = parse_markdown_alt_options(alt) else {
            return full.to_string();
        };

        let mut new_attrs = attrs.replacen(
            alt_caps.get(0).unwrap().as_str(),
            &format!(r#" alt="{}""#, actual_alt),
            1,
        );

        if let Some(width) = options.width {
            new_attrs.push_str(&format!(r#" width="{}""#, width));
        }

        if let Some(height) = options.height {
            new_attrs.push_str(&format!(r#" height="{}""#, height));
        }

        if options.pdf_hidden {
            new_attrs.push_str(r#" data-pdf-hidden="true""#);
        }

        format!("<img{} />", new_attrs)
    })
}

#[tauri::command]
fn convert_markdown(content: &str) -> String {
    let normalized = normalize_indented_fenced_code_blocks(&process_obsidian_embeds(content));
    let (processed, math) = obsidian_syntax::preprocess(&normalized);

    let mut options = ComrakOptions {
        extension: ComrakExtensionOptions {
            strikethrough: true,
            table: true,
            autolink: true,
            tasklist: true,
            superscript: false,
            footnotes: true,
            description_lists: true,
            ..ComrakExtensionOptions::default()
        },
        ..ComrakOptions::default()
    };
    options.render.unsafe_ = true;
    options.render.hardbreaks = true;
    options.render.sourcepos = true;
    options.extension.header_ids = Some(String::new());

    let html = markdown_to_html(&processed, &options);
    obsidian_syntax::restore_math(&process_markdown_image_sizes(&html), &math)
}

fn indentation_width(value: &str) -> usize {
    value.chars().map(|ch| if ch == '\t' { 4 } else { 1 }).sum()
}

fn split_leading_indent(line: &str) -> (&str, &str) {
    let index = line
        .char_indices()
        .find(|(_, ch)| *ch != ' ' && *ch != '\t')
        .map(|(index, _)| index)
        .unwrap_or(line.len());

    (&line[..index], &line[index..])
}

fn parse_fence_marker(line: &str) -> Option<(char, usize)> {
    let marker = line.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }

    let count = line.chars().take_while(|ch| *ch == marker).count();
    if count < 3 {
        return None;
    }

    Some((marker, count))
}

fn is_fence_end(line: &str, marker: char, minimum_count: usize) -> bool {
    let (indent, trimmed) = split_leading_indent(line);
    if indentation_width(indent) > 3 {
        return false;
    }

    let count = trimmed.chars().take_while(|ch| *ch == marker).count();
    count >= minimum_count && trimmed[count..].trim().is_empty()
}

fn normalize_indented_fenced_code_blocks(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut normalized = Vec::with_capacity(lines.len());
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        let (indent, trimmed) = split_leading_indent(line);

        if indentation_width(indent) >= 4 && parse_fence_marker(trimmed).is_some() {
            let indent_prefix = indent.to_string();
            let (marker, minimum_count) = parse_fence_marker(trimmed).unwrap();
            normalized.push(trimmed.to_string());
            index += 1;

            while index < lines.len() {
                let current = lines[index];
                let dedented = current.strip_prefix(&indent_prefix).unwrap_or(current);
                normalized.push(dedented.to_string());

                if is_fence_end(dedented, marker, minimum_count) {
                    index += 1;
                    break;
                }

                index += 1;
            }

            continue;
        }

        normalized.push(line.to_string());
        index += 1;
    }

    let mut output = normalized.join("\n");
    if content.ends_with('\n') {
        output.push('\n');
    }
    output
}

#[tauri::command]
fn open_markdown(path: String) -> Result<String, String> {
    let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
    Ok(convert_markdown(&content))
}

#[tauri::command]
fn render_markdown(content: String) -> String {
    convert_markdown(&content)
}

#[cfg(test)]
mod tests {
    use super::{
        attachment_root_name, convert_markdown, copy_file_to_attachment,
        normalize_indented_fenced_code_blocks, read_file_change_stamp, save_bytes_to_attachment,
    };
    use std::{
        env, fs, thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn renders_obsidian_embed_with_width() {
        let html = convert_markdown("![[image.png|300]]");

        assert!(html.contains(
            r#"<img src="image.png" width="300" alt="image.png" data-sourcepos="1:1-1:18" />"#
        ));
    }

    #[test]
    fn records_source_lines_for_obsidian_embeds() {
        let html = convert_markdown("# Title\n\n![[first.png]]\n\ntext ![[second.pdf]]\n");

        assert!(html.contains(r#"src="first.png" alt="first.png" data-sourcepos="3:1-3:14""#));
        assert!(html.contains(r#"src="second.pdf" alt="second.pdf" data-sourcepos="5:6-5:20""#));
    }

    #[test]
    fn renders_markdown_image_with_width_from_alt() {
        let html = convert_markdown("![preview|300](image.png)");

        assert!(html.contains(r#"src="image.png""#));
        assert!(html.contains(r#"alt="preview""#));
        assert!(html.contains(r#"width="300""#));
        assert!(!html.contains(r#"alt="preview|300""#));
    }

    #[test]
    fn renders_markdown_image_with_width_and_height_from_alt() {
        let html = convert_markdown("![preview|300x200](image.png)");

        assert!(html.contains(r#"src="image.png""#));
        assert!(html.contains(r#"alt="preview""#));
        assert!(html.contains(r#"width="300""#));
        assert!(html.contains(r#"height="200""#));
        assert!(!html.contains(r#"alt="preview|300x200""#));
    }

    #[test]
    fn keeps_non_numeric_markdown_alt_suffixes_untouched() {
        let html = convert_markdown("![preview|full](image.png)");

        assert!(html.contains(r#"src="image.png""#));
        assert!(html.contains(r#"alt="preview|full""#));
        assert!(!html.contains(r#"width=""#));
        assert!(!html.contains(r#"height=""#));
    }

    #[test]
    fn uses_last_pipe_when_parsing_markdown_alt_sizes() {
        let html = convert_markdown("![foo|bar|320](image.png)");

        assert!(html.contains(r#"src="image.png""#));
        assert!(html.contains(r#"alt="foo|bar""#));
        assert!(html.contains(r#"width="320""#));
        assert!(!html.contains(r#"alt="foo|bar|320""#));
    }

    #[test]
    fn renders_markdown_pdf_with_hidden_flag() {
        let html = convert_markdown("![sample|600x800|hidden](sample.pdf)");

        assert!(html.contains(r#"src="sample.pdf""#));
        assert!(html.contains(r#"alt="sample""#));
        assert!(html.contains(r#"width="600""#));
        assert!(html.contains(r#"height="800""#));
        assert!(html.contains(r#"data-pdf-hidden="true""#));
    }

    #[test]
    fn renders_obsidian_pdf_embed_with_hidden_flag() {
        let html = convert_markdown("![[sample.pdf|600x800|hidden]]");

        assert!(html.contains(r#"src="sample.pdf""#));
        assert!(html.contains(r#"alt="sample.pdf""#));
        assert!(html.contains(r#"width="600""#));
        assert!(html.contains(r#"height="800""#));
        assert!(html.contains(r#"data-pdf-hidden="true""#));
    }

    #[test]
    fn normalizes_indented_fenced_code_blocks() {
        let normalized = normalize_indented_fenced_code_blocks(
            "    ```powershell\n    # Install Node.js\n    winget install OpenJS.NodeJS\n    ```\n",
        );

        assert_eq!(
            normalized,
            "```powershell\n# Install Node.js\nwinget install OpenJS.NodeJS\n```\n"
        );
    }

    #[test]
    fn renders_indented_fenced_code_blocks_with_language() {
        let html = convert_markdown(
            "    ```powershell\n    # Install Node.js\n    winget install OpenJS.NodeJS\n    ```\n",
        );

        assert!(html.contains(r#"class="language-powershell""#));
        assert!(html.contains("winget install OpenJS.NodeJS"));
    }

    #[test]
    fn file_change_stamp_changes_when_file_content_changes() {
        let path = unique_test_path("watch-change");
        fs::write(&path, "old").unwrap();

        let initial = read_file_change_stamp(&path);

        thread::sleep(Duration::from_millis(20));
        fs::write(&path, "new content").unwrap();

        let updated = read_file_change_stamp(&path);

        assert_ne!(initial, updated);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn file_change_stamp_reports_missing_file() {
        let path = unique_test_path("watch-missing");

        let stamp = read_file_change_stamp(&path);

        assert!(!stamp.exists);
    }

    #[test]
    fn copy_file_to_attachment_stores_images_in_attachment_root() {
        let dir = unique_test_dir("attachment-copy-image");
        fs::create_dir_all(&dir).unwrap();

        let document_path = dir.join("note.md");
        fs::write(&document_path, "# note").unwrap();

        let source_path = dir.join("source.png");
        fs::write(&source_path, [1_u8, 2, 3]).unwrap();

        let relative_path = copy_file_to_attachment(
            source_path.to_string_lossy().into_owned(),
            document_path.to_string_lossy().into_owned(),
            "pasted.png".to_string(),
            true,
        )
        .unwrap();

        let attachment_root = dir.join(attachment_root_name(&document_path));

        assert_eq!(
            relative_path,
            format!("{}/pasted.png", attachment_root_name(&document_path))
        );
        assert!(attachment_root.join("pasted.png").exists());
        assert!(!attachment_root.join("images").exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_bytes_to_attachment_stores_images_in_attachment_root() {
        let dir = unique_test_dir("attachment-save-image");
        fs::create_dir_all(&dir).unwrap();

        let document_path = dir.join("note.md");
        fs::write(&document_path, "# note").unwrap();

        let relative_path = save_bytes_to_attachment(
            document_path.to_string_lossy().into_owned(),
            vec![4_u8, 5, 6],
            "clipboard.png".to_string(),
            true,
        )
        .unwrap();

        let attachment_root = dir.join(attachment_root_name(&document_path));

        assert_eq!(
            relative_path,
            format!("{}/clipboard.png", attachment_root_name(&document_path))
        );
        assert!(attachment_root.join("clipboard.png").exists());
        assert!(!attachment_root.join("images").exists());

        let _ = fs::remove_dir_all(dir);
    }

    fn unique_test_path(label: &str) -> std::path::PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("markpad-{label}-{suffix}.md"))
    }

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        env::temp_dir().join(format!("markpad-{label}-{suffix}"))
    }
}

fn sanitize_attachment_dir_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|ch| {
            !matches!(*ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !ch.is_control()
        })
        .collect();

    let trimmed = cleaned
        .trim()
        .trim_end_matches(|c| c == '.' || c == ' ')
        .trim();

    if trimmed.is_empty() {
        "document".to_string()
    } else {
        trimmed.chars().take(100).collect()
    }
}

fn attachment_root_name(doc_path: &Path) -> String {
    let name = doc_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    format!(".attachment_{}", sanitize_attachment_dir_name(name))
}

fn attachment_root_dir(doc_path: &Path) -> Result<PathBuf, String> {
    let doc_dir = doc_path.parent().ok_or("Invalid document path")?;
    Ok(doc_dir.join(attachment_root_name(doc_path)))
}

#[cfg(target_os = "windows")]
fn hide_attachment_dir(path: &Path) {
    use std::process::Command;

    let _ = Command::new("attrib")
        .args(&["+H", path.to_str().unwrap_or("")])
        .output();
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), String> {
    if !source.exists() {
        return Ok(());
    }

    fs::create_dir_all(destination).map_err(|e| format!("Failed to create directory: {}", e))?;

    for entry in fs::read_dir(source).map_err(|e| format!("Failed to read directory: {}", e))? {
        let entry = entry.map_err(|e| format!("Failed to read entry: {}", e))?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());

        if source_path.is_dir() {
            copy_dir_recursive(&source_path, &destination_path)?;
        } else {
            fs::copy(&source_path, &destination_path)
                .map_err(|e| format!("Failed to copy file: {}", e))?;
        }
    }

    Ok(())
}

#[tauri::command]
fn read_file_content(path: String) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| e.to_string())
}

#[tauri::command]
fn read_binary_file(path: String) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| e.to_string())
}

#[tauri::command]
fn save_file_content(path: String, content: String) -> Result<(), String> {
    fs::write(path, content).map_err(|e| e.to_string())
}

#[tauri::command]
fn prepare_save_as_content(
    source_document_path: String,
    target_document_path: String,
    content: String,
) -> Result<String, String> {
    let source_doc_path = Path::new(&source_document_path);
    let target_doc_path = Path::new(&target_document_path);

    let source_root_name = attachment_root_name(source_doc_path);
    let target_root_name = attachment_root_name(target_doc_path);

    if source_root_name == target_root_name {
        return Ok(content);
    }

    let encoded_source_root = urlencoding::encode(&source_root_name).into_owned();
    let encoded_target_root = urlencoding::encode(&target_root_name).into_owned();

    Ok(content
        .replace(
            &format!("{}/", source_root_name),
            &format!("{}/", encoded_target_root),
        )
        .replace(
            &format!("{}/", encoded_source_root),
            &format!("{}/", encoded_target_root),
        ))
}

#[tauri::command]
fn copy_attachments_for_save_as(
    source_document_path: String,
    target_document_path: String,
) -> Result<(), String> {
    let source_doc_path = Path::new(&source_document_path);
    let target_doc_path = Path::new(&target_document_path);

    let source_root_dir = attachment_root_dir(source_doc_path)?;
    let target_root_dir = attachment_root_dir(target_doc_path)?;

    if source_root_dir == target_root_dir || !source_root_dir.exists() {
        return Ok(());
    }

    copy_dir_recursive(&source_root_dir, &target_root_dir)?;

    #[cfg(target_os = "windows")]
    hide_attachment_dir(&target_root_dir);

    Ok(())
}

#[tauri::command]
fn open_file_folder(path: String) -> Result<(), String> {
    opener::reveal(path).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_file(old_path: String, new_path: String) -> Result<(), String> {
    fs::rename(old_path, new_path).map_err(|e| e.to_string())
}

#[tauri::command]
fn watch_file(
    handle: AppHandle,
    state: State<'_, WatcherState>,
    path: String,
) -> Result<(), String> {
    let watcher = spawn_polling_watcher(handle, path);
    replace_watcher(&state, Some(watcher));
    Ok(())
}

#[tauri::command]
fn unwatch_file(state: State<'_, WatcherState>) -> Result<(), String> {
    replace_watcher(&state, None);
    Ok(())
}

#[tauri::command]
fn copy_file_to_attachment(
    source_path: String,
    document_path: String,
    target_filename: String,
    is_image: bool,
) -> Result<String, String> {
    let _ = is_image;

    // Validate document path
    let doc_path = Path::new(&document_path);
    if !doc_path.exists() {
        return Err("Document must be saved first".to_string());
    }

    let attach_root_name = attachment_root_name(doc_path);
    let attach_root = attachment_root_dir(doc_path)?;
    let attach_dir = attach_root.clone();
    let subdir = attach_root_name.clone();

    let is_new_folder = !attach_root.exists();

    // Create directory
    fs::create_dir_all(&attach_dir).map_err(|e| format!("Failed to create directory: {}", e))?;

    // Set hidden attribute on the attachment folder on Windows (only when newly created)
    #[cfg(target_os = "windows")]
    if is_new_folder && attach_root.exists() {
        hide_attachment_dir(&attach_root);
    }

    // Handle filename conflicts (add counter)
    let mut target_path = attach_dir.join(&target_filename);
    let mut counter = 1;

    if target_path.exists() {
        let stem = Path::new(&target_filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let ext = Path::new(&target_filename)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        while target_path.exists() {
            let new_name = if ext.is_empty() {
                format!("{}_{}", stem, counter)
            } else {
                format!("{}_{}.{}", stem, counter, ext)
            };
            target_path = attach_dir.join(new_name);
            counter += 1;
        }
    }

    // Copy file
    fs::copy(&source_path, &target_path).map_err(|e| format!("Failed to copy file: {}", e))?;

    // Return relative path
    let filename = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid filename")?;
    let relative_path = format!("{}/{}", subdir, filename);
    Ok(relative_path)
}

fn save_bytes_to_attachment(
    document_path: String,
    file_data: Vec<u8>,
    filename: String,
    is_image: bool,
) -> Result<String, String> {
    let _ = is_image;

    let doc_path = Path::new(&document_path);
    if !doc_path.exists() {
        return Err("Document must be saved first".to_string());
    }

    let attach_root_name = attachment_root_name(doc_path);
    let attach_root = attachment_root_dir(doc_path)?;
    let attach_dir = attach_root.clone();
    let subdir = attach_root_name.clone();

    let is_new_folder = !attach_root.exists();

    fs::create_dir_all(&attach_dir).map_err(|e| format!("Failed to create directory: {}", e))?;

    #[cfg(target_os = "windows")]
    if is_new_folder && attach_root.exists() {
        hide_attachment_dir(&attach_root);
    }

    let mut target_path = attach_dir.join(&filename);
    let mut counter = 1;

    if target_path.exists() {
        let stem = Path::new(&filename)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let ext = Path::new(&filename)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        while target_path.exists() {
            let new_name = if ext.is_empty() {
                format!("{}_{}", stem, counter)
            } else {
                format!("{}_{}.{}", stem, counter, ext)
            };
            target_path = attach_dir.join(new_name);
            counter += 1;
        }
    }

    fs::write(&target_path, file_data).map_err(|e| format!("Failed to write file: {}", e))?;

    let saved_filename = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid filename")?;

    Ok(format!("{}/{}", subdir, saved_filename))
}

#[tauri::command]
fn save_clipboard_file(
    document_path: String,
    file_data: Vec<u8>,
    filename: String,
    is_image: bool,
) -> Result<String, String> {
    save_bytes_to_attachment(document_path, file_data, filename, is_image)
}

#[tauri::command]
fn open_file(path: String) -> Result<(), String> {
    opener::open(path).map_err(|e| format!("Failed to open file: {}", e))
}

#[tauri::command]
fn cleanup_unused_attachments(
    document_path: String,
    content: String,
) -> Result<CleanupResult, String> {
    // Validate document path
    let doc_path = Path::new(&document_path);
    if !doc_path.exists() {
        return Ok(CleanupResult {
            deleted_count: 0,
            used_files: vec![],
            checked_files: vec![],
        });
    }

    let doc_dir = doc_path.parent().ok_or("Invalid document path")?;
    let attach_root_name = attachment_root_name(doc_path);
    let attach_dir = doc_dir.join(&attach_root_name);

    // If the current document's attachment directory doesn't exist, nothing to clean up
    if !attach_dir.exists() {
        return Ok(CleanupResult {
            deleted_count: 0,
            used_files: vec![],
            checked_files: vec![],
        });
    }

    fn path_variations(path: &str) -> Vec<String> {
        fn build_variants(
            segments: &[&str],
            index: usize,
            current: &mut Vec<String>,
            variants: &mut Vec<String>,
        ) {
            if index == segments.len() {
                variants.push(current.join("/"));
                return;
            }

            let raw = segments[index].to_string();
            current.push(raw.clone());
            build_variants(segments, index + 1, current, variants);
            current.pop();

            let encoded = urlencoding::encode(segments[index]).into_owned();
            if encoded != raw {
                current.push(encoded);
                build_variants(segments, index + 1, current, variants);
                current.pop();
            }
        }

        let segments: Vec<&str> = path.split('/').collect();
        let mut variants = Vec::new();
        build_variants(&segments, 0, &mut Vec::new(), &mut variants);

        if let Ok(decoded) = urlencoding::decode(path) {
            let decoded = decoded.into_owned();
            if !variants.contains(&decoded) {
                variants.push(decoded.clone());
            }

            let decoded_segments: Vec<&str> = decoded.split('/').collect();
            build_variants(&decoded_segments, 0, &mut Vec::new(), &mut variants);
        }

        variants.sort();
        variants.dedup();
        variants
    }

    fn is_referenced_in_content(content: &str, path: &str) -> bool {
        let markdown_link = format!("({})", path);
        let obsidian_embed = format!("[[{}]]", path);
        let obsidian_sized = format!("[[{}|", path);

        content.contains(&markdown_link)
            || content.contains(&obsidian_embed)
            || content.contains(&obsidian_sized)
    }

    let mut deleted_count = 0;
    let mut checked_files = Vec::new();
    let mut used_files = Vec::new();

    fn walk_dir(
        dir: &Path,
        base: &Path,
        content: &str,
        used: &mut Vec<String>,
        deleted: &mut usize,
        checked: &mut Vec<String>,
    ) -> Result<(), String> {
        if !dir.is_dir() {
            return Ok(());
        }

        let entries = fs::read_dir(dir).map_err(|e| format!("Failed to read directory: {}", e))?;

        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read entry: {}", e))?;
            let path = entry.path();

            if path.is_dir() {
                walk_dir(&path, base, content, used, deleted, checked)?;
            } else if path.is_file() {
                let rel_path = path
                    .strip_prefix(base)
                    .map_err(|e| format!("Failed to get relative path: {}", e))?;
                let rel_path_str = rel_path.to_string_lossy().replace("\\", "/");

                checked.push(rel_path_str.clone());

                let is_used = path_variations(&rel_path_str)
                    .iter()
                    .any(|variant| is_referenced_in_content(content, variant));

                if is_used {
                    used.push(rel_path_str);
                } else if let Err(_e) = fs::remove_file(&path) {
                    // Ignore deletion errors
                } else {
                    *deleted += 1;
                }
            }
        }

        Ok(())
    }

    walk_dir(
        &attach_dir,
        doc_dir,
        &content,
        &mut used_files,
        &mut deleted_count,
        &mut checked_files,
    )?;

    // Clean up empty directories
    fn remove_empty_dirs(dir: &Path) -> Result<(), String> {
        if !dir.is_dir() {
            return Ok(());
        }

        let entries = fs::read_dir(dir).map_err(|e| format!("Failed to read directory: {}", e))?;

        let mut has_files = false;
        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read entry: {}", e))?;
            let path = entry.path();

            if path.is_dir() {
                remove_empty_dirs(&path)?;
                // Check if dir still exists after recursive cleanup
                if path.exists() {
                    has_files = true;
                }
            } else {
                has_files = true;
            }
        }

        // Remove directory if empty
        if !has_files {
            let _ = fs::remove_dir(dir);
        }

        Ok(())
    }

    let _ = remove_empty_dirs(&attach_dir);

    Ok(CleanupResult {
        deleted_count,
        used_files,
        checked_files,
    })
}

struct AppState {
    startup_file: Mutex<Option<String>>,
}

/// Working directory the process was launched with, captured before it is released.
static LAUNCH_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

fn resolve_launch_path(arg: &str) -> String {
    let path = Path::new(arg);
    if path.is_absolute() {
        return arg.to_string();
    }

    match LAUNCH_DIR.get().and_then(Option::as_ref) {
        Some(dir) => dir.join(path).display().to_string(),
        None => arg.to_string(),
    }
}

fn cli_file_args() -> Vec<String> {
    std::env::args()
        .skip(1)
        .filter(|arg| !arg.starts_with('-'))
        .map(|arg| resolve_launch_path(&arg))
        .collect()
}

/// On Windows a process's working directory keeps an open handle that blocks deleting
/// that directory and all of its ancestors. Explorer launches file associations with the
/// file's folder as the working directory, so move to the executable's folder once the
/// launch directory has been captured for resolving relative CLI paths.
fn release_launch_dir() {
    let _ = LAUNCH_DIR.set(std::env::current_dir().ok());

    #[cfg(target_os = "windows")]
    {
        let neutral_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::env::set_current_dir(neutral_dir);
    }
}

#[tauri::command]
fn send_markdown_path(state: State<'_, AppState>) -> Vec<String> {
    let mut files = cli_file_args();

    if let Some(startup_path) = state.startup_file.lock().unwrap().as_ref() {
        if !files.contains(startup_path) {
            files.insert(0, startup_path.clone());
        }
    }

    files
}

#[tauri::command]
fn save_theme(app: AppHandle, theme: String) -> Result<(), String> {
    let config_dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    let theme_path = config_dir.join("theme.txt");
    fs::write(theme_path, theme).map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_app_mode() -> String {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--uninstall") {
        return "uninstall".to_string();
    }

    let current_exe = std::env::current_exe().unwrap_or_default();
    let exe_name = current_exe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();

    let is_installer_mode =
        args.iter().any(|arg| arg == "--install") || exe_name.contains("installer");

    if setup::is_installed() {
        "app".to_string()
    } else {
        if is_installer_mode {
            "installer".to_string()
        } else {
            "app".to_string()
        }
    }
}

#[tauri::command]
fn is_win11() -> bool {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::*;
        use winreg::RegKey;

        let hklim = RegKey::predef(HKEY_LOCAL_MACHINE);
        if let Ok(current_version) =
            hklim.open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
        {
            if let Ok(current_build) = current_version.get_value::<String, _>("CurrentBuild") {
                if let Ok(build_num) = current_build.parse::<u32>() {
                    return build_num >= 22000;
                }
            }
        }
    }
    false
}

#[tauri::command]
fn get_system_fonts() -> Vec<String> {
    use font_kit::source::SystemSource;
    let source = SystemSource::new();
    let mut families = source.all_families().unwrap_or_default();
    families.sort();
    families.dedup();
    families
}

#[tauri::command]
fn get_os_type() -> String {
    #[cfg(target_os = "macos")]
    {
        "macos".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        "windows".to_string()
    }
    #[cfg(target_os = "linux")]
    {
        "linux".to_string()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        "unknown".to_string()
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    {
        std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    #[cfg(target_os = "windows")]
    {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--enable-features=SmoothScrolling",
        );
    }

    tauri::Builder::default()
        .manage(AppState {
            startup_file: Mutex::new(None),
        })
        .manage(WatcherState {
            watcher: Mutex::new(None),
        })
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard::init())
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            println!("Single Instance Args: {:?}", args);

            let path_str = args
                .iter()
                .skip(1)
                .find(|a| !a.starts_with("-"))
                .map(|a| a.as_str())
                .unwrap_or("");

            if !path_str.is_empty() {
                let path = std::path::Path::new(path_str);
                let resolved_path = if path.is_absolute() {
                    path_str.to_string()
                } else {
                    let cwd_path = std::path::Path::new(&cwd);
                    cwd_path.join(path).display().to_string()
                };

                let _ = app
                    .get_webview_window("main")
                    .expect("no main window")
                    .emit("file-path", resolved_path);
            }
            let _ = app
                .get_webview_window("main")
                .expect("no main window")
                .set_focus();
        }))
        .plugin(tauri_plugin_prevent_default::init())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED
                        | tauri_plugin_window_state::StateFlags::VISIBLE
                        | tauri_plugin_window_state::StateFlags::FULLSCREEN,
                )
                .build(),
        )
        .setup(|app| {
            release_launch_dir();

            let args: Vec<String> = std::env::args().collect();
            println!("Setup Args: {:?}", args);

            let current_exe = std::env::current_exe().unwrap_or_default();
            let exe_name = current_exe
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let is_installer_mode =
                args.iter().any(|arg| arg == "--install") || exe_name.contains("installer");

            let label = if is_installer_mode {
                "installer"
            } else {
                "main"
            };

            let mut window_builder = tauri::WebviewWindowBuilder::new(
                app,
                label,
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("Markpad")
            .inner_size(900.0, 650.0)
            .min_inner_size(400.0, 300.0)
            .visible(false)
            .resizable(true)
            .shadow(false)
            .center();

            #[cfg(target_os = "macos")]
            {
                window_builder = window_builder
                    .decorations(true)
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            #[cfg(not(target_os = "macos"))]
            {
                window_builder = window_builder.decorations(false);
            }

            let _window = window_builder.build()?;

            let config_dir = app.path().app_config_dir()?;
            let theme_path = config_dir.join("theme.txt");
            let theme_pref =
                fs::read_to_string(theme_path).unwrap_or_else(|_| "system".to_string());

            let window = app.get_webview_window(label).unwrap();

            let bg_color = match theme_pref.as_str() {
                "dark" => Some(tauri::window::Color(24, 24, 24, 255)),
                "light" => Some(tauri::window::Color(253, 253, 253, 255)),
                _ => {
                    if let Ok(t) = window.theme() {
                        match t {
                            tauri::Theme::Dark => Some(tauri::window::Color(24, 24, 24, 255)),
                            _ => Some(tauri::window::Color(253, 253, 253, 255)),
                        }
                    } else {
                        Some(tauri::window::Color(253, 253, 253, 255))
                    }
                }
            };

            let _ = window.set_background_color(bg_color);

            let _ = _window.set_shadow(true);

            let window = app.get_webview_window(label).unwrap();

            if let Some(path) = cli_file_args().first() {
                let _ = window.emit("file-path", path.as_str());
            }

            // If installer, force size (this will be saved to installer-state, not main-state)
            if is_installer_mode {
                let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                    width: 450.0,
                    height: 550.0,
                }));
                let _ = window.center();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_markdown,
            render_markdown,
            send_markdown_path,
            read_file_content,
            read_binary_file,
            save_file_content,
            prepare_save_as_content,
            copy_attachments_for_save_as,
            get_app_mode,
            setup::install_app,
            setup::uninstall_app,
            setup::check_install_status,
            is_win11,
            open_file_folder,
            rename_file,
            watch_file,
            unwatch_file,
            show_window,
            save_theme,
            get_system_fonts,
            get_os_type,
            copy_file_to_attachment,
            save_clipboard_file,
            open_file,
            cleanup_unused_attachments,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, _event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = _event {
                if let Some(url) = urls.first() {
                    if let Ok(path_buf) = url.to_file_path() {
                        let path_str = path_buf.to_string_lossy().to_string();

                        let state = _app_handle.state::<AppState>();
                        *state.startup_file.lock().unwrap() = Some(path_str.clone());

                        if let Some(window) = _app_handle.get_webview_window("main") {
                            let _ = window.emit("file-path", path_str);
                            let _ = window.set_focus();
                        }
                    }
                }
            }
        });
}
