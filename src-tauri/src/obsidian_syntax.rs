//! Obsidian syntax that comrak doesn't handle on its own: `[[wikilinks]]` and LaTeX math
//! (`$inline$`, `$$display$$`). See https://obsidian.md/help/advanced-syntax.
//!
//! Both are rewritten before comrak parses the document, skipping code blocks and code spans.
//! Math is swapped for private-use placeholder characters so Markdown escapes and emphasis
//! can't mangle the TeX, then put back verbatim after rendering for KaTeX in the frontend.
//! Line counts never change, so comrak's `data-sourcepos` lines stay accurate.

use comrak::Anchorizer;
use std::ops::Range;

use super::{escape_html_attr, is_fence_end, parse_fence_marker};

// Placeholders use plane 16 private-use characters, which documents practically never contain
// (unlike U+E000.., which icon fonts claim). Being non-alphanumeric, they never end up in
// heading ids either.
const MATH_OPEN_START: char = '\u{10FF00}';
const MATH_OPEN_END: char = '\u{10FF01}';
const MATH_CLOSE_START: char = '\u{10FF02}';
const MATH_CLOSE_END: char = '\u{10FF03}';
/// Fills the continuation lines of a multi-line display math block.
const MATH_CONTINUATION: char = '\u{10FF04}';
/// An escaped `\$`, rendered as a literal dollar that KaTeX won't pair up.
const ESCAPED_DOLLAR: char = '\u{10FF05}';
const DIGIT_BASE: u32 = 0x10FF10;

const ESCAPED_DOLLAR_HTML: &str = "<span class='math-escaped-dollar'>$</span>";

/// Math sources lifted out of the Markdown, indexed by their placeholder number.
pub struct ProtectedMath(Vec<String>);

/// Rewrites wikilinks to Markdown links and protects math. Pair with [`restore_math`].
pub fn preprocess(content: &str) -> (String, ProtectedMath) {
    let mut math = Vec::new();
    let mut output = String::with_capacity(content.len());
    let mut position = 0;

    for code in code_ranges(content) {
        output.push_str(&rewrite_text(&content[position..code.start], &mut math));
        output.push_str(&content[code.clone()]);
        position = code.end;
    }
    output.push_str(&rewrite_text(&content[position..], &mut math));

    (output, ProtectedMath(math))
}

/// Puts the protected math back into the rendered HTML, HTML-escaped for KaTeX's auto-render.
pub fn restore_math(html: &str, math: &ProtectedMath) -> String {
    let mut output = String::with_capacity(html.len());
    let mut rest = html;

    while let Some(start) = rest.find(MATH_OPEN_START) {
        output.push_str(&rest[..start]);
        let after_open = &rest[start + MATH_OPEN_START.len_utf8()..];

        let restored = after_open.find(MATH_OPEN_END).and_then(|digits_end| {
            let index = parse_placeholder_digits(&after_open[..digits_end])?;
            let close = close_marker(index);
            let close_start = after_open.find(&close)?;
            let source = math.0.get(index)?;
            Some((escape_html_attr(source), close_start + close.len()))
        });

        match restored {
            Some((source, consumed)) => {
                output.push_str(&source);
                rest = &after_open[consumed..];
            }
            None => rest = after_open,
        }
    }
    output.push_str(rest);

    output
        .replace(MATH_CONTINUATION, "")
        .replace(ESCAPED_DOLLAR, ESCAPED_DOLLAR_HTML)
}

fn rewrite_text(text: &str, math: &mut Vec<String>) -> String {
    rewrite_wikilinks(&protect_math(text, math))
}

/// Byte ranges of fenced code blocks and inline code spans, in order.
fn code_ranges(content: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut fence: Option<(char, usize, usize)> = None; // marker, length, start offset
    let mut prose_start = 0;
    let mut offset = 0;

    for line in content.split_inclusive('\n') {
        let line_end = offset + line.len();
        let body = strip_container_prefix(line.trim_end_matches(['\r', '\n']));

        match fence {
            Some((marker, length, start)) => {
                if is_fence_end(body, marker, length) {
                    ranges.push(start..line_end);
                    fence = None;
                    prose_start = line_end;
                }
            }
            None => {
                if let Some((marker, length)) = parse_fence_marker(body.trim_start()) {
                    push_code_spans(content, prose_start..offset, &mut ranges);
                    fence = Some((marker, length, offset));
                }
            }
        }
        offset = line_end;
    }

    match fence {
        // An unclosed fence runs to the end of the document.
        Some((_, _, start)) => ranges.push(start..content.len()),
        None => push_code_spans(content, prose_start..content.len(), &mut ranges),
    }
    ranges
}

/// Inline code spans: a run of N backticks up to the next run of exactly N, within a paragraph.
fn push_code_spans(content: &str, range: Range<usize>, ranges: &mut Vec<Range<usize>>) {
    let bytes = content.as_bytes();
    let mut index = range.start;

    while index < range.end {
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }

        let run = backtick_run(bytes, index, range.end);
        let mut search = index + run;
        let mut closed = None;
        while search < range.end {
            if bytes[search] == b'`' {
                let candidate = backtick_run(bytes, search, range.end);
                if candidate == run {
                    closed = Some(search + candidate);
                    break;
                }
                search += candidate;
            } else if bytes[search] == b'\n' && starts_blank_line(&content[search..range.end]) {
                break;
            } else {
                search += 1;
            }
        }

        match closed {
            Some(end) => {
                ranges.push(index..end);
                index = end;
            }
            None => index += run,
        }
    }
}

fn backtick_run(bytes: &[u8], start: usize, end: usize) -> usize {
    bytes[start..end]
        .iter()
        .take_while(|byte| **byte == b'`')
        .count()
}

/// True at a newline that ends a paragraph (the following line is blank).
fn starts_blank_line(text: &str) -> bool {
    text.strip_prefix('\n')
        .map(|rest| {
            strip_container_prefix(rest.split('\n').next().unwrap_or(""))
                .trim()
                .is_empty()
        })
        .unwrap_or(false)
}

/// Strips leading indentation and blockquote markers, which belong to the enclosing container.
fn container_prefix_len(line: &str) -> usize {
    let mut length = 0;
    for (index, ch) in line.char_indices() {
        match ch {
            ' ' | '\t' | '>' => length = index + 1,
            _ => break,
        }
    }
    length
}

fn strip_container_prefix(line: &str) -> &str {
    &line[container_prefix_len(line)..]
}

fn protect_math(text: &str, math: &mut Vec<String>) -> String {
    let mut output = String::with_capacity(text.len());
    let mut index = 0;

    while index < text.len() {
        let rest = &text[index..];

        if let Some(after) = rest.strip_prefix('\\') {
            match after.chars().next() {
                Some('$') => {
                    output.push(ESCAPED_DOLLAR);
                    index += 2;
                }
                // Keep escape pairs together so `\\$x$` still opens math.
                Some(ch) => {
                    output.push('\\');
                    output.push(ch);
                    index += 1 + ch.len_utf8();
                }
                None => {
                    output.push('\\');
                    index += 1;
                }
            }
            continue;
        }

        if rest.starts_with("$$") {
            if let Some(length) = find_display_math(rest) {
                push_display_math(&rest[..length], math, &mut output);
                index += length;
            } else {
                output.push_str("$$");
                index += 2;
            }
            continue;
        }

        if rest.starts_with('$') {
            if let Some(length) = find_inline_math(rest) {
                push_math_placeholder(&rest[..length], math, &mut output);
                index += length;
            } else {
                output.push('$');
                index += 1;
            }
            continue;
        }

        let ch = rest.chars().next().unwrap();
        output.push(ch);
        index += ch.len_utf8();
    }

    output
}

/// Byte length of a backslash escape (`\` plus the escaped character) at the start of `text`.
fn escape_len(text: &str) -> Option<usize> {
    let escaped = text.strip_prefix('\\')?;
    Some(1 + escaped.chars().next().map_or(0, char::len_utf8))
}

/// Length of a `$$ ... $$` block starting at `text`, which may span lines but not a blank line.
fn find_display_math(text: &str) -> Option<usize> {
    let body = &text[2..];
    let mut index = 0;

    while index < body.len() {
        let rest = &body[index..];
        if let Some(length) = escape_len(rest) {
            index += length;
        } else if rest.starts_with("$$") {
            return (!body[..index].trim().is_empty()).then_some(index + 4);
        } else if starts_blank_line(rest) {
            return None;
        } else {
            index += rest.chars().next().unwrap().len_utf8();
        }
    }
    None
}

/// Length of a `$...$` span on one line. Like Pandoc, the opening `$` must be followed by a
/// non-space and the closing one preceded by a non-space and not followed by a digit, so
/// prices such as "$5 and $10" stay plain text.
fn find_inline_math(text: &str) -> Option<usize> {
    let body = &text[1..];
    if body.starts_with(|ch: char| ch.is_whitespace() || ch == '$') {
        return None;
    }

    let mut index = 0;
    while index < body.len() {
        let rest = &body[index..];
        if let Some(length) = escape_len(rest) {
            index += length;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        match ch {
            '\n' => return None,
            '$' => {
                let before_is_space = body[..index].ends_with(char::is_whitespace);
                let next_is_digit = rest[1..].starts_with(|ch: char| ch.is_ascii_digit());
                if index > 0 && !before_is_space && !next_is_digit {
                    return Some(index + 2);
                }
                index += 1;
            }
            _ => index += ch.len_utf8(),
        }
    }
    None
}

fn push_math_placeholder(source: &str, math: &mut Vec<String>, output: &mut String) {
    let index = math.len();
    math.push(source.to_string());
    output.push_str(&open_marker(index));
    output.push_str(&close_marker(index));
}

/// Keeps every line of the block (with its container prefix) so the block structure and
/// source lines survive; the TeX itself is stored without those prefixes.
fn push_display_math(block: &str, math: &mut Vec<String>, output: &mut String) {
    let index = math.len();
    let mut lines = block.split('\n');
    let mut source = lines.next().unwrap_or("").to_string();
    output.push_str(&open_marker(index));

    let mut lines = lines.peekable();
    while let Some(line) = lines.next() {
        let prefix_length = container_prefix_len(line);
        source.push('\n');
        source.push_str(&line[prefix_length..]);
        output.push('\n');
        output.push_str(&line[..prefix_length]);
        // The closing line carries the close marker instead.
        if lines.peek().is_some() {
            output.push(MATH_CONTINUATION);
        }
    }

    output.push_str(&close_marker(index));
    math.push(source);
}

fn placeholder_digits(index: usize) -> String {
    index
        .to_string()
        .chars()
        .map(|digit| char::from_u32(DIGIT_BASE + digit.to_digit(10).unwrap()).unwrap())
        .collect()
}

fn parse_placeholder_digits(digits: &str) -> Option<usize> {
    if digits.is_empty() {
        return None;
    }
    digits.chars().try_fold(0usize, |value, ch| {
        let digit = (ch as u32)
            .checked_sub(DIGIT_BASE)
            .filter(|digit| *digit < 10)?;
        value.checked_mul(10)?.checked_add(digit as usize)
    })
}

fn open_marker(index: usize) -> String {
    format!(
        "{MATH_OPEN_START}{}{MATH_OPEN_END}",
        placeholder_digits(index)
    )
}

fn close_marker(index: usize) -> String {
    format!(
        "{MATH_CLOSE_START}{}{MATH_CLOSE_END}",
        placeholder_digits(index)
    )
}

/// `[[Note]]`, `[[Note|Alias]]`, `[[Note#Heading]]`, `[[#Heading]]` and, inside tables,
/// `[[Note\|Alias]]` become Markdown links relative to the current file. Targets without an
/// extension point to `.md` notes; headings use comrak's heading ids.
fn rewrite_wikilinks(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = rest.find("[[") {
        let is_embed = rest[..start].ends_with('!');
        let after = &rest[start + 2..];
        let link = after
            .find("]]")
            .filter(|end| !is_embed && !after[..*end].contains(['[', ']', '\n']))
            .and_then(|end| wikilink_to_markdown(&after[..end]).map(|link| (link, end)));

        output.push_str(&rest[..start]);
        match link {
            Some((markdown, end)) => {
                output.push_str(&markdown);
                rest = &after[end + 2..];
            }
            None => {
                output.push_str("[[");
                rest = after;
            }
        }
    }
    output.push_str(rest);
    output
}

fn wikilink_to_markdown(inner: &str) -> Option<String> {
    let inner = inner.replace("\\|", "|");
    let (target, alias) = match inner.split_once('|') {
        Some((target, alias)) => (target.trim(), Some(alias.trim())),
        None => (inner.trim(), None),
    };
    let (path, heading) = match target.split_once('#') {
        Some((path, heading)) => (path.trim(), Some(heading.trim())),
        None => (target, None),
    };
    // Block references (`#^id`) have no rendered anchor, so they link to the note itself.
    let heading = heading.filter(|heading| !heading.is_empty() && !heading.starts_with('^'));
    if path.is_empty() && heading.is_none() {
        return None;
    }

    let mut href = String::new();
    if !path.is_empty() {
        href.push_str(&encode_link_path(path));
        if !has_file_extension(path) {
            href.push_str(".md");
        }
    }
    if let Some(heading) = heading {
        href.push('#');
        href.push_str(&Anchorizer::new().anchorize(heading.to_string()));
    }

    let text = match (alias.filter(|alias| !alias.is_empty()), heading) {
        (Some(alias), _) => alias.to_string(),
        (None, Some(heading)) if path.is_empty() => heading.to_string(),
        (None, Some(heading)) => format!("{path} > {heading}"),
        (None, None) => path.to_string(),
    };

    Some(format!("[{}]({href})", escape_link_text(&text)))
}

fn has_file_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=5).contains(&extension.len())
            && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
    })
}

/// Percent-encodes what would end or confuse a Markdown link destination; the frontend
/// decodes each path segment with `decodeURIComponent`.
fn encode_link_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            ' ' => encoded.push_str("%20"),
            '%' => encoded.push_str("%25"),
            '(' => encoded.push_str("%28"),
            ')' => encoded.push_str("%29"),
            '<' => encoded.push_str("%3C"),
            '>' => encoded.push_str("%3E"),
            '#' => encoded.push_str("%23"),
            '?' => encoded.push_str("%3F"),
            '\\' => encoded.push('/'),
            _ => encoded.push(ch),
        }
    }
    encoded
}

fn escape_link_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '[' | ']' | '*' | '_' | '`' | '<' | '>' | '~') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{preprocess, restore_math};
    use crate::convert_markdown;

    fn math_of(markdown: &str) -> Vec<String> {
        preprocess(markdown).1 .0
    }

    #[test]
    fn keeps_tex_escapes_and_emphasis_markers_verbatim() {
        let html = convert_markdown(r"Inline $a*b*c \{x\} \, y$ end.");
        assert!(html.contains(r"$a*b*c \{x\} \, y$"), "{html}");
        assert!(!html.contains("<em>"));
    }

    #[test]
    fn keeps_display_math_lines_and_source_positions() {
        let markdown =
            "# T\n\n$$\n\\begin{aligned} a &= b \\\\\n c &= d \\end{aligned}\n$$\n\nafter\n";
        let html = convert_markdown(markdown);
        assert!(
            html.contains("$$\n\\begin{aligned} a &amp;= b \\\\\nc &amp;= d \\end{aligned}\n$$"),
            "{html}"
        );
        assert!(!html.contains("<br />\n c"));
        assert!(
            html.contains(r#"<p data-sourcepos="8:1-8:5">after</p>"#),
            "{html}"
        );
    }

    #[test]
    fn strips_blockquote_markers_from_display_math() {
        assert_eq!(
            math_of("> $$\n> x^2\n> $$\n"),
            vec!["$$\nx^2\n$$".to_string()]
        );
        let html = convert_markdown("> $$\n> x^2\n> $$\n");
        assert!(html.contains("<blockquote"), "{html}");
        assert!(html.contains("$$\nx^2\n$$"), "{html}");
    }

    #[test]
    fn leaves_prices_and_escaped_dollars_alone() {
        assert!(math_of("costs $5 and $10 total").is_empty());
        assert!(math_of("$ x $").is_empty());

        let html = convert_markdown(r"Pay \$5, not $x$.");
        assert!(
            html.contains("Pay <span class='math-escaped-dollar'>$</span>5, not $x$."),
            "{html}"
        );
    }

    #[test]
    fn renders_multibyte_text_inside_inline_code() {
        let html = convert_markdown("파일 `한글_경로.md` 및 ``메모 📝`값``");
        assert!(html.contains("한글_경로.md</code>"), "{html}");
        assert!(html.contains("메모 📝`값</code>"), "{html}");
    }

    #[test]
    fn ignores_math_and_wikilinks_in_code() {
        let markdown = "`$a*b$ [[Note]]`\n\n```\n$$x$$ [[Note]]\n```\n";
        let (processed, math) = preprocess(markdown);
        assert_eq!(processed, markdown);
        assert!(math.0.is_empty());
    }

    #[test]
    fn protects_pipes_in_table_math() {
        let html = convert_markdown("| a | b |\n| - | - |\n| $|x|$ | 2 |\n");
        assert!(html.contains("$|x|$</td>"), "{html}");
    }

    #[test]
    fn restore_tolerates_unknown_placeholders() {
        let (_, math) = preprocess("$x$");
        let restored = restore_math("\u{10FF00}\u{10FF19}\u{10FF01}rest", &math);
        assert!(restored.ends_with("rest"), "{restored:?}");
    }

    #[test]
    fn renders_wikilinks() {
        let html = convert_markdown(
            "[[Note]] [[My Note|Alias]] [[Note#Some Heading!]] [[#Top]] [[doc.pdf]]",
        );
        assert!(html.contains(r#"href="Note.md">Note</a>"#), "{html}");
        assert!(html.contains(r#"href="My%20Note.md">Alias</a>"#), "{html}");
        assert!(
            html.contains(r#"href="Note.md#some-heading">Note &gt; Some Heading!</a>"#),
            "{html}"
        );
        assert!(html.contains(r##"href="#top">Top</a>"##), "{html}");
        assert!(html.contains(r#"href="doc.pdf">doc.pdf</a>"#), "{html}");
    }

    #[test]
    fn renders_escaped_pipes_in_tables() {
        let markdown =
            "| Link | Image |\n| :-- | --: |\n| [[Note\\|Alias]] | ![[pic.png\\|200]] |\n";
        let html = convert_markdown(markdown);
        assert!(html.contains(r#"href="Note.md">Alias</a></td>"#), "{html}");
        assert!(
            html.contains(r#"align="left""#) && html.contains(r#"align="right""#),
            "{html}"
        );
        assert!(
            html.contains(r#"<img src="pic.png" width="200" alt="pic.png""#),
            "{html}"
        );
    }

    #[test]
    fn leaves_unmatched_brackets_alone() {
        assert_eq!(
            preprocess("a [[ b ]] c [[]] [[x").0,
            "a [b](b.md) c [[]] [[x"
        );
    }
}
