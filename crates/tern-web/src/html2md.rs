//! HTML → Markdown conversion built on `scraper`.
//!
//! Ported from `internal/web/html2md.go`. The converter walks the parsed DOM in
//! document order, collapses insignificant whitespace, drops navigation and
//! script noise, and emits Markdown blocks separated by blank lines.

use scraper::{ElementRef, Html, Node};
use url::Url;

use crate::net::collapse_whitespace;

/// Elements whose content never belongs in the converted output.
const SKIPPED_ELEMENTS: [&str; 8] = [
    "script", "style", "noscript", "svg", "nav", "header", "footer", "aside",
];

/// Converts an HTML document to clean Markdown.
///
/// Returns the document title (when a `<title>` element exists) alongside the
/// converted body.
pub fn html_to_markdown(document: &str) -> (String, String) {
    html_to_markdown_base(document, "")
}

/// Behaves like [`html_to_markdown`] but resolves relative links and image
/// sources against `base_url`.
pub fn html_to_markdown_base(document: &str, base_url: &str) -> (String, String) {
    let doc = Html::parse_document(document);
    let mut converter = Converter::new(base_url);
    converter.walk_document(&doc);
    converter.finish()
}

/// Returns the collapsed plain text of an HTML fragment.
///
/// Used for search-result titles and snippets.
pub(crate) fn strip_html(fragment: &str) -> String {
    let doc = Html::parse_fragment(fragment);
    let mut text = String::new();
    let mut stack = vec![doc.tree.root()];
    while let Some(node) = stack.pop() {
        if let Node::Text(content) = node.value() {
            text.push_str(&content.text);
            text.push(' ');
        }
        let mut children: Vec<_> = node.children().collect();
        children.reverse();
        stack.extend(children);
    }
    collapse_whitespace(&text)
}

/// How text inside a subtree should be collected.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextMode {
    /// Concatenate text nodes only.
    Plain,
    /// Concatenate text nodes, translating `<br>` to a space.
    Cell,
    /// Concatenate text nodes, translating `<br>` to a newline.
    Pre,
}

fn subtree_text(element: ElementRef<'_>, mode: TextMode) -> String {
    let mut text = String::new();
    let mut stack = vec![*element];
    while let Some(node) = stack.pop() {
        match node.value() {
            Node::Text(content) => text.push_str(&content.text),
            Node::Element(element) => {
                let is_br = element.name() == "br";
                if is_br && mode == TextMode::Pre {
                    text.push('\n');
                } else if is_br && mode == TextMode::Cell {
                    text.push(' ');
                }
            }
            _ => {}
        }
        let mut children: Vec<_> = node.children().collect();
        children.reverse();
        stack.extend(children);
    }
    text
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Close,
}

struct ListState {
    ordered: bool,
    index: usize,
}

struct Converter {
    bufs: Vec<String>,
    title: String,
    base: Option<Url>,
    pending_space: bool,
    lists: Vec<ListState>,
    links: Vec<Option<String>>,
}

impl Converter {
    fn new(base_url: &str) -> Self {
        let base = Url::parse(base_url.trim()).ok();
        Self {
            bufs: vec![String::new()],
            title: String::new(),
            base,
            pending_space: false,
            lists: Vec::new(),
            links: Vec::new(),
        }
    }

    fn walk_document(&mut self, doc: &Html) {
        let mut stack = vec![(doc.tree.root(), Phase::Open)];
        while let Some((node, phase)) = stack.pop() {
            match phase {
                Phase::Close => {
                    if let Some(element) = ElementRef::wrap(node) {
                        self.end_element(element);
                    }
                }
                Phase::Open => {
                    let mut descend = true;
                    match node.value() {
                        Node::Text(content) => self.handle_text(&content.text),
                        Node::Element(_) => {
                            let Some(element) = ElementRef::wrap(node) else {
                                continue;
                            };
                            let name = element.value().name();
                            if SKIPPED_ELEMENTS.contains(&name) {
                                descend = false;
                            } else if name == "title" {
                                let title =
                                    collapse_whitespace(&subtree_text(element, TextMode::Plain));
                                if !title.is_empty() {
                                    self.title = title;
                                }
                                descend = false;
                            } else if self.start_element(element) {
                                stack.push((node, Phase::Close));
                            } else {
                                descend = false;
                            }
                        }
                        _ => {}
                    }
                    if descend {
                        let mut children: Vec<_> = node.children().collect();
                        children.reverse();
                        for child in children {
                            stack.push((child, Phase::Open));
                        }
                    }
                }
            }
        }
    }

    // -- buffer helpers ---------------------------------------------------

    fn buffer(&self) -> &str {
        self.bufs.last().map(String::as_str).unwrap_or("")
    }

    fn buffer_mut(&mut self) -> &mut String {
        self.bufs
            .last_mut()
            .expect("converter always keeps one buffer")
    }

    fn write(&mut self, text: &str) {
        self.buffer_mut().push_str(text);
    }

    fn trim_trailing_spaces(&mut self) {
        let buffer = self.buffer_mut();
        let trimmed = buffer.trim_end_matches([' ', '\t']).len();
        buffer.truncate(trimmed);
    }

    fn trailing_newlines(&self) -> usize {
        self.buffer()
            .chars()
            .rev()
            .take_while(|&c| c == '\n')
            .count()
    }

    /// Ensures content begins in a new Markdown block.
    ///
    /// Inside list items a single newline is enough; elsewhere a blank line
    /// separates blocks.
    fn block_start(&mut self) {
        self.pending_space = false;
        self.trim_trailing_spaces();
        if self.buffer().is_empty() {
            return;
        }
        let want = if self.lists.is_empty() { 2 } else { 1 };
        let have = self.trailing_newlines();
        if have < want {
            self.write(&"\n".repeat(want - have));
        }
    }

    fn flush_space(&mut self) {
        if !self.pending_space {
            return;
        }
        self.pending_space = false;
        let needs_space = match self.buffer().chars().last() {
            None => false,
            Some(' ') | Some('\t') | Some('\n') => false,
            Some(_) => true,
        };
        if needs_space {
            self.write(" ");
        }
    }

    fn handle_text(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_whitespace() {
                self.pending_space = true;
                continue;
            }
            self.flush_space();
            self.buffer_mut().push(ch);
        }
    }

    fn resolve_url(&self, raw: &str) -> String {
        let raw = raw.trim();
        if raw.is_empty() {
            return String::new();
        }
        let Some(base) = &self.base else {
            return raw.to_string();
        };
        match base.join(raw) {
            Ok(url) => url.to_string(),
            Err(_) => raw.to_string(),
        }
    }

    // -- element handlers -------------------------------------------------

    /// Starts an element. Returns `true` when its children should be visited.
    fn start_element(&mut self, element: ElementRef<'_>) -> bool {
        match element.value().name() {
            "pre" => {
                self.emit_pre(element);
                false
            }
            "code" => {
                self.emit_inline_code(element);
                false
            }
            "table" => {
                self.emit_table(element);
                false
            }
            "br" => {
                self.pending_space = false;
                self.trim_trailing_spaces();
                self.write("\n");
                false
            }
            "hr" => {
                self.block_start();
                self.write("---");
                self.block_start();
                false
            }
            "img" => {
                self.emit_image(element);
                false
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = element.value().name().as_bytes()[1] - b'0';
                self.block_start();
                self.write(&"#".repeat(level as usize));
                self.write(" ");
                true
            }
            "p" | "div" | "section" | "article" | "main" | "figure" | "figcaption" | "details"
            | "summary" => true,
            "ul" | "ol" => {
                self.block_start();
                self.lists.push(ListState {
                    ordered: element.value().name() == "ol",
                    index: 0,
                });
                true
            }
            "li" => {
                self.list_item_start();
                true
            }
            "blockquote" => {
                self.block_start();
                self.bufs.push(String::new());
                true
            }
            "strong" | "b" => {
                self.flush_space();
                self.write("**");
                self.pending_space = false;
                true
            }
            "em" | "i" => {
                self.flush_space();
                self.write("*");
                self.pending_space = false;
                true
            }
            "a" => {
                self.flush_space();
                let href = self.resolve_url(element.value().attr("href").unwrap_or(""));
                let active =
                    !href.is_empty() && !href.to_ascii_lowercase().starts_with("javascript:");
                if active {
                    self.write("[");
                    self.pending_space = false;
                }
                self.links.push(if active { Some(href) } else { None });
                true
            }
            _ => true,
        }
    }

    fn end_element(&mut self, element: ElementRef<'_>) {
        match element.value().name() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.block_start(),
            "p" | "div" | "section" | "article" | "main" | "figure" | "figcaption" | "details"
            | "summary" => self.block_start(),
            "ul" | "ol" => {
                self.lists.pop();
                self.block_start();
            }
            "li" => {
                self.pending_space = false;
                self.trim_trailing_spaces();
            }
            "blockquote" => self.finish_blockquote(),
            "strong" | "b" => {
                self.write("**");
                self.pending_space = false;
            }
            "em" | "i" => {
                self.write("*");
                self.pending_space = false;
            }
            "a" => {
                if let Some(link) = self.links.pop() {
                    if let Some(href) = link {
                        self.write("](");
                        self.write(&href);
                        self.write(")");
                    }
                    self.pending_space = false;
                }
            }
            _ => {}
        }
    }

    fn list_item_start(&mut self) {
        self.pending_space = false;
        self.trim_trailing_spaces();
        if !self.buffer().is_empty() && !self.buffer().ends_with('\n') {
            self.write("\n");
        }
        let depth = self.lists.len().saturating_sub(1);
        let indent = "  ".repeat(depth);
        let marker = match self.lists.last_mut() {
            Some(state) if state.ordered => {
                state.index += 1;
                format!("{}. ", state.index)
            }
            _ => "- ".to_string(),
        };
        self.write(&indent);
        self.write(&marker);
    }

    fn emit_pre(&mut self, element: ElementRef<'_>) {
        let language = element
            .descendent_elements()
            .find(|child| child.value().name() == "code")
            .map(code_language)
            .unwrap_or_default();

        let content = subtree_text(element, TextMode::Pre);
        let content = content.replace("\r\n", "\n").replace('\r', "\n");
        let content = content.trim_matches('\n');
        if content.trim().is_empty() {
            return;
        }

        let mut fence = String::from("```");
        while content.contains(&fence) {
            fence.push('`');
        }

        self.block_start();
        self.write(&fence);
        self.write(&language);
        self.write("\n");
        self.write(content);
        self.write("\n");
        self.write(&fence);
        self.block_start();
    }

    fn emit_inline_code(&mut self, element: ElementRef<'_>) {
        let content = collapse_whitespace(&subtree_text(element, TextMode::Plain));
        if content.is_empty() {
            return;
        }
        let fence = if content.contains('`') { "``" } else { "`" };
        self.flush_space();
        self.write(fence);
        self.write(&content);
        self.write(fence);
        self.pending_space = false;
    }

    fn emit_image(&mut self, element: ElementRef<'_>) {
        let src = self.resolve_url(element.value().attr("src").unwrap_or(""));
        if src.is_empty() {
            return;
        }
        self.flush_space();
        let alt = collapse_whitespace(element.value().attr("alt").unwrap_or(""));
        self.write("![");
        self.write(&alt);
        self.write("](");
        self.write(&src);
        self.write(")");
        self.pending_space = false;
    }

    fn emit_table(&mut self, element: ElementRef<'_>) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for row in element
            .descendent_elements()
            .filter(|candidate| candidate.value().name() == "tr")
        {
            let cells: Vec<String> = row
                .descendent_elements()
                .filter(|cell| matches!(cell.value().name(), "td" | "th"))
                .map(|cell| collapse_whitespace(&subtree_text(cell, TextMode::Cell)))
                .map(|cell| cell.replace('|', "\\|"))
                .collect();
            if !cells.is_empty() {
                rows.push(cells);
            }
        }
        if rows.is_empty() {
            return;
        }

        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }

        let mut normalized = vec![vec![String::new(); cols]; rows.len()];
        for (index, row) in rows.iter().enumerate() {
            for (column, cell) in row.iter().enumerate() {
                normalized[index][column] = cell.clone();
            }
        }

        let mut widths = vec![3usize; cols];
        for row in &normalized {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(cell.chars().count());
            }
        }

        let format_row = |row: &[String]| {
            let mut line = String::from("|");
            for (column, cell) in row.iter().enumerate() {
                line.push(' ');
                line.push_str(cell);
                for _ in cell.chars().count()..widths[column] {
                    line.push(' ');
                }
                line.push_str(" |");
            }
            line
        };

        let mut lines = Vec::with_capacity(normalized.len() + 1);
        lines.push(format_row(&normalized[0]));
        let mut separator = String::from("|");
        for width in &widths {
            separator.push(' ');
            separator.push_str(&"-".repeat(*width));
            separator.push_str(" |");
        }
        lines.push(separator);
        for row in &normalized[1..] {
            lines.push(format_row(row));
        }

        self.block_start();
        self.write(&lines.join("\n"));
        self.block_start();
    }

    fn finish_blockquote(&mut self) {
        if self.bufs.len() <= 1 {
            return;
        }
        let content = self.bufs.pop().unwrap_or_default();
        let content = content.trim();
        if content.is_empty() {
            return;
        }
        let quoted: Vec<String> = content
            .split('\n')
            .map(|line| {
                let line = line.trim_end_matches([' ', '\t']);
                if line.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {line}")
                }
            })
            .collect();
        self.block_start();
        self.write(&quoted.join("\n"));
        self.block_start();
    }

    fn finish(mut self) -> (String, String) {
        // Fold buffers that were never closed (defensive: the DOM closes
        // every element, but the buffer stack must never be dropped).
        while self.bufs.len() > 1 {
            let content = self.bufs.pop().unwrap_or_default();
            self.block_start();
            self.write(content.trim());
        }
        let markdown = self
            .bufs
            .first()
            .map(|buffer| normalize_markdown(buffer))
            .unwrap_or_default();
        (self.title, markdown)
    }
}

fn code_language(element: ElementRef<'_>) -> String {
    let class = element.value().attr("class").unwrap_or("");
    let classes: Vec<&str> = class.split_whitespace().collect();
    for class in &classes {
        if let Some(language) = class.strip_prefix("language-") {
            return sanitize_language(language);
        }
    }
    for class in &classes {
        if let Some(language) = class.strip_prefix("lang-") {
            return sanitize_language(language);
        }
    }
    element
        .value()
        .attr("data-lang")
        .map(sanitize_language)
        .unwrap_or_default()
}

fn sanitize_language(language: &str) -> String {
    language
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '_' | '#' | '.'))
        .collect()
}

/// Normalizes line endings, trims trailing whitespace, and collapses runs of
/// blank lines to a single blank line.
fn normalize_markdown(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<&str> = Vec::new();
    let mut blanks = 0usize;
    for line in text.split('\n') {
        let line = line.trim_end_matches([' ', '\t']);
        if line.is_empty() {
            blanks += 1;
            continue;
        }
        if blanks > 0 && !out.is_empty() {
            out.push("");
        }
        blanks = 0;
        out.push(line);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE_HTML: &str = include_str!("../testdata/article.html");
    const ARTICLE_MD: &str = include_str!("../testdata/article.golden.md");
    const INLINE_HTML: &str = include_str!("../testdata/inline.html");
    const INLINE_MD: &str = include_str!("../testdata/inline.golden.md");
    const TABLES_HTML: &str = include_str!("../testdata/tables.html");
    const TABLES_MD: &str = include_str!("../testdata/tables.golden.md");

    fn golden(content: &str) -> String {
        content
            .replace("\r\n", "\n")
            .trim_end_matches('\n')
            .to_string()
    }

    #[test]
    fn golden_fixtures_match() {
        let cases = [
            ("article", ARTICLE_HTML, ARTICLE_MD, "Go Concurrency & You"),
            ("inline", INLINE_HTML, INLINE_MD, ""),
            ("tables", TABLES_HTML, TABLES_MD, ""),
        ];
        for (name, html, expected, title) in cases {
            let (got_title, markdown) = html_to_markdown(html);
            assert_eq!(got_title, title, "{name}: title mismatch");
            assert_eq!(
                markdown,
                golden(expected),
                "{name}: markdown mismatch\n--- got ---\n{markdown}\n--- want ---\n{}",
                golden(expected)
            );
        }
    }

    #[test]
    fn relative_links_resolve_against_base() {
        let doc = r#"<html><body><article>
            <p><a href="channels">channels</a></p>
            <p><a href="/docs/intro">intro</a></p>
            <p><img src="../img/logo.png" alt="Logo"></p>
            <p><a href="https://other.example/x">external</a></p>
        </article></body></html>"#;

        let (_, markdown) = html_to_markdown_base(doc, "https://example.com/articles/post");
        for want in [
            "[channels](https://example.com/articles/channels)",
            "[intro](https://example.com/docs/intro)",
            "![Logo](https://example.com/img/logo.png)",
            "[external](https://other.example/x)",
        ] {
            assert!(
                markdown.contains(want),
                "markdown missing {want:?}:\n{markdown}"
            );
        }
    }

    #[test]
    fn non_content_is_skipped() {
        let doc = r#"<html><head><title>Skip &amp; Test</title><style>.x{}</style></head>
        <body>
        <nav>navigation here</nav>
        <header>header here</header>
        <aside>aside here</aside>
        <footer>footer here</footer>
        <noscript>noscript here</noscript>
        <svg><text>svg here</text></svg>
        <!-- a comment that must not appear -->
        <script>var x = "script here";</script>
        <main><p>real content</p></main>
        </body></html>"#;

        let (title, markdown) = html_to_markdown(doc);
        assert_eq!(title, "Skip & Test");
        assert!(markdown.contains("real content"), "{markdown}");
        for unwanted in [
            "navigation here",
            "header here",
            "aside here",
            "footer here",
            "noscript here",
            "svg here",
            "script here",
            "a comment",
            "Skip & Test",
        ] {
            assert!(
                !markdown.contains(unwanted),
                "markdown contains skipped content {unwanted:?}: {markdown}"
            );
        }
    }

    #[test]
    fn nested_lists_and_long_code_fence() {
        let doc = "<ul><li>one<ul><li>two<ol><li>three</li></ol></li></ul></li></ul>\n\
            <pre><code class=\"language-md\">outer\n```\ninner fence\n```\nend</code></pre>";

        let (_, markdown) = html_to_markdown(doc);
        let want =
            "- one\n  - two\n    1. three\n\n````md\nouter\n```\ninner fence\n```\nend\n````";
        assert_eq!(markdown, want);
    }

    #[test]
    fn strip_html_collapses_markup() {
        assert_eq!(
            strip_html("Hello <b>world</b> &amp; <i>friends</i><br>next"),
            "Hello world & friends next"
        );
    }

    #[test]
    fn inline_code_with_backticks_uses_longer_fence() {
        let (_, markdown) = html_to_markdown("<p><code>a `b` c</code></p>");
        assert_eq!(markdown, "``a `b` c``");
    }

    #[test]
    fn empty_document_yields_empty_markdown() {
        let (title, markdown) = html_to_markdown("");
        assert_eq!(title, "");
        assert_eq!(markdown, "");
    }

    #[test]
    fn script_text_containing_tags_is_dropped() {
        let doc = "<html><body><script>if (1 < 2) { document.write('<p>x</p>'); }</script>\
            <p>kept</p></body></html>";
        let (_, markdown) = html_to_markdown(doc);
        assert_eq!(markdown, "kept");
    }
}
