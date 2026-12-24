//! Makes the Markdown that people write on GitHub safe to show.
//!
//! `TextView` opens whatever a link points to, and on Windows that can start
//! a program (`file:`). So only HTTPS links stay links (R-101); the rest show
//! their address. Images aren't loaded, so they become links, and HTML turns
//! into the Markdown it stands for.

use std::ops::Range;

use gh_rustop_state::platform::launch::valid_https_url;
use markdown::ParseOptions;
use markdown::mdast::Node;

/// Text nested deeper than this is shown as it was written: drawing it could
/// run out of stack.
const MAX_DEPTH: usize = 32;
/// Rewriting one thing can uncover another, such as an image in a bad link.
const MAX_PASSES: usize = 6;

/// `raw` with nothing in it that `TextView` shouldn't get. `None` when it
/// can only be shown as plain text.
pub fn safe_markdown(raw: &str) -> Option<String> {
    let mut text = raw.replace("\r\n", "\n");
    for _ in 0..MAX_PASSES {
        if too_complex(&text) {
            return None;
        }
        // The parser and options `TextView` uses, so it sees the same thing.
        let ast = markdown::to_mdast(&text, &ParseOptions::gfm()).ok()?;
        let mut pass = Pass { text: &text, edits: Vec::new(), href: None };
        pass.visit(&ast, 0, false)?;
        let edits = pass.edits;
        if edits.is_empty() {
            return Some(text);
        }
        for (range, new) in edits.into_iter().rev() {
            text.replace_range(range, &new);
        }
    }
    None
}

/// Whether parsing could take seconds or run out of stack.
fn too_complex(text: &str) -> bool {
    let count = |set: &str| text.chars().filter(|c| set.contains(*c)).count();
    let nested = |line: &str| {
        let marks = line.split(|c: char| !(c.is_whitespace() || c.is_ascii_digit() || ">-+*.)".contains(c))).next().unwrap_or_default();
        marks.matches('>').count() + marks.split_whitespace().count() > 2 * MAX_DEPTH
    };
    count("*_~") > 4000 || count("|") > 4000 || count("[") > 8000 || text.lines().any(nested)
}

struct Pass<'a> {
    text: &'a str,
    /// In order, never overlapping.
    edits: Vec<(Range<usize>, String)>,
    /// Where the HTML link that's open goes.
    href: Option<String>,
}

impl Pass<'_> {
    /// `None` when the text is nested too deeply.
    fn visit(&mut self, node: &Node, depth: usize, in_link: bool) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let at = node.position().map(|p| p.start.offset..p.end.offset)?;
        let new = match node {
            Node::Link(l) if !valid_https_url(&l.url) => {
                let label = l.children.first().zip(l.children.last()).and_then(|(a, b)| {
                    let (a, b) = (a.position()?, b.position()?);
                    self.text.get(a.start.offset..b.end.offset)
                });
                Some(link_text(label.unwrap_or_default(), &l.url))
            }
            Node::Definition(d) if !valid_https_url(&d.url) => Some(String::new()),
            Node::Image(i) if in_link || self.href.is_some() => Some(escape(&i.alt)),
            Node::Image(i) => Some(image_link(&i.alt, &i.url)),
            Node::ImageReference(i) => Some(escape(&i.alt)),
            // Lost when drawn; a plain line break isn't.
            Node::Break(_) => Some("\n".into()),
            Node::Html(h) if !is_br(&h.value) => Some(self.html(&h.value)),
            _ => None,
        };
        if let Some(new) = new {
            self.edits.push((at, new));
            return Some(());
        }
        let in_link = in_link || matches!(node, Node::Link(_) | Node::LinkReference(_));
        for child in node.children().into_iter().flatten() {
            self.visit(child, depth + 1, in_link)?;
        }
        Some(())
    }

    /// The Markdown for a piece of HTML: one tag inside a paragraph, or a
    /// whole block.
    fn html(&mut self, html: &str) -> String {
        let mut out = String::new();
        let mut rest = html;
        while let Some(start) = rest.find('<') {
            push_text(&mut out, &rest[..start]);
            rest = &rest[start..];
            let comment = rest.starts_with("<!--");
            let end = if comment { rest.find("-->").map(|i| i + 3) } else { rest.find('>').map(|i| i + 1) };
            let Some(end) = end else { break };
            if !comment {
                self.tag(&rest[..end], &mut out);
            }
            rest = &rest[end..];
        }
        push_text(&mut out, if rest.starts_with('<') { "" } else { rest });
        out
    }

    fn tag(&mut self, tag: &str, out: &mut String) {
        let name: String = tag.trim_start_matches(['<', '/']).chars().take_while(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
        let closes = tag.starts_with("</");
        match name.as_str() {
            "a" if closes => {
                if let Some(url) = self.href.take() {
                    out.push_str(&format!("](<{url}>)"));
                }
            }
            "a" => {
                if let Some(url) = attribute(tag, "href").filter(|u| self.href.is_none() && valid_https_url(u)) {
                    out.push('[');
                    self.href = Some(url.into());
                }
            }
            "img" => {
                let alt = attribute(tag, "alt").unwrap_or_default();
                match attribute(tag, "src") {
                    Some(src) if self.href.is_none() => out.push_str(&image_link(alt, src)),
                    _ => out.push_str(&escape(alt)),
                }
            }
            "br" => out.push('\n'),
            "li" if !closes => out.push_str("\n- "),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if !closes => out.push_str("\n\n### "),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "ul" | "ol" | "pre" | "blockquote" | "summary" | "table" => out.push_str("\n\n"),
            "tr" if !closes => out.push('\n'),
            "td" | "th" if closes => out.push(' '),
            _ => {}
        }
    }
}

fn is_br(html: &str) -> bool {
    matches!(html.to_ascii_lowercase().as_str(), "<br>" | "<br/>" | "<br />")
}

/// The value of `name` in an HTML tag.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let at = lower.match_indices(name).find(|(i, _)| lower[..*i].ends_with(|c: char| c.is_whitespace()))?.0;
    let value = tag[at + name.len()..].trim_start().strip_prefix('=')?.trim_start();
    match value.chars().next()? {
        q @ ('"' | '\'') => value[1..].split(q).next(),
        _ => value.split(|c: char| c.is_whitespace() || c == '>').next(),
    }
}

/// HTML text: runs of spaces and line breaks are one space.
fn push_text(out: &mut String, text: &str) {
    if text.starts_with(char::is_whitespace) && !out.is_empty() && !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    out.push_str(&escape(&words));
    if text.ends_with(char::is_whitespace) && !words.is_empty() {
        out.push(' ');
    }
}

/// `text` as Markdown that shows it unchanged.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\`*_[]<>#|~".contains(c) {
            out.push('\\');
        }
        out.push(if c == '\n' { ' ' } else { c });
    }
    out
}

fn image_link(alt: &str, url: &str) -> String {
    let alt = if alt.trim().is_empty() { "image".into() } else { escape(alt) };
    if valid_https_url(url) && !url.contains(['<', '>']) { format!("[{alt}](<{url}>)") } else { alt }
}

/// A link that isn't offered: its label (Markdown), and where it goes.
fn link_text(label: &str, url: &str) -> String {
    let code = |s: &str| if s.contains('`') || s.contains('\n') { escape(s) } else { format!("`{s}`") };
    // An address on its own.
    if url.strip_suffix(label).is_some_and(|scheme| matches!(scheme, "" | "http://" | "mailto:")) {
        return code(if label.is_empty() { url } else { label });
    }
    // Headings of the page it was written for.
    if url.is_empty() || url.starts_with('#') { label.to_string() } else { format!("{label} ({})", code(url)) }
}

#[cfg(test)]
mod tests {
    use super::{Node, ParseOptions, safe_markdown, valid_https_url};

    /// Whether the parser finds nothing to open but HTTPS links.
    fn is_safe(text: &str) -> bool {
        fn ok(n: &Node) -> bool {
            let this = match n {
                Node::Link(l) => valid_https_url(&l.url),
                Node::Definition(d) => valid_https_url(&d.url),
                Node::Html(h) => super::is_br(&h.value),
                Node::Image(_) | Node::ImageReference(_) => false,
                _ => true,
            };
            this && n.children().into_iter().flatten().all(ok)
        }
        ok(&markdown::to_mdast(text, &ParseOptions::gfm()).unwrap())
    }

    #[::core::prelude::v1::test]
    fn only_https_links_stay_links() {
        for (raw, shown) in [
            ("[docs](https://a.b/c) and *more*", "[docs](https://a.b/c) and *more*"),
            ("[x](file:///c:/run.exe)", "x (`file:///c:/run.exe`)"),
            ("é [**x**](ms-calculator:) ü", "é **x** (`ms-calculator:`) ü"),
            ("[x](../README.md#a)", "x (`../README.md#a`)"),
            ("[x](#usage)", "x"),
            ("see http://a.b/c, www.a.com and me@a.com", "see `http://a.b/c`, `www.a.com` and `me@a.com`"),
            ("<http://a.b> <https://a.b>", "`http://a.b` <https://a.b>"),
            ("[x][r] [y][s]\n\n[r]: file:///c\n[s]: https://a.b", "\\"),
            ("![shot](https://a.b/i.png) ![x](file:///c)", "[shot](<https://a.b/i.png>) x"),
            ("[![ci](https://a.b/i.svg)](https://a.b)", "[ci](https://a.b)"),
            ("[![ci](https://a.b/i.svg)](file:///c)", "[ci](<https://a.b/i.svg>) (`file:///c`)"),
            ("`file:///c` and\n\n```\n<img src=x>\n```", "`file:///c` and\n\n```\n<img src=x>\n```"),
        ] {
            let safe = safe_markdown(raw).unwrap();
            assert!(is_safe(&safe), "{raw:?} became {safe:?}");
            if shown != "\\" {
                assert_eq!(safe, shown);
            }
        }
    }

    #[::core::prelude::v1::test]
    fn html_becomes_markdown() {
        for (raw, shown) in [
            ("<!-- Describe your change -->\nFixes it", "\nFixes it"),
            ("a <!-- b --> c<br>d", "a  c<br>d"),
            ("Press <kbd>Ctrl</kbd> <a href=\"https://a.b?x=1&amp;y\">here</a>", "Press Ctrl [here](<https://a.b?x=1&amp;y>)"),
            ("<a href='file:///c'>x</a> <a onclick=y href=javascript:z>w</a>", "x w"),
            ("<img width=\"9\" alt=\"a [b]\" src=\"https://a.b/i\" />", "[a \\[b\\]](<https://a.b/i>)"),
            ("<img src=\"file://host/share\">", "image"),
            ("<details>\n<summary>Release *notes*</summary>\n\nHi\n\n</details>", "\n\nRelease \\*notes\\*\n\n\n\nHi\n\n"),
            ("<ul>\n<li><a href=\"https://a.b/1\">#1</a> Fix\n x</li>\n<li>Two</li>\n</ul>", "\n\n\n- [\\#1](<https://a.b/1>) Fix x\n- Two\n\n"),
        ] {
            let safe = safe_markdown(raw).unwrap();
            assert!(is_safe(&safe), "{raw:?} became {safe:?}");
            assert_eq!(safe.replace(" \n", "\n"), shown);
        }
    }

    // These made the parser take seconds or run out of stack.
    #[::core::prelude::v1::test]
    fn hostile_nesting_is_shown_as_plain_text() {
        for raw in [">".repeat(60_000), "- ".repeat(30_000), "*".repeat(60_000), "**a ".repeat(15_000), "a|b\n-|-\n".to_string() + &"x|y\n".repeat(15_000)] {
            assert_eq!(safe_markdown(&raw), None);
        }
        assert_eq!(safe_markdown(&format!("{}x", "> ".repeat(super::MAX_DEPTH + 1))), None);
        assert!(safe_markdown(&format!("{}\n\n{}\n\n> > - 1. x", "-".repeat(500), "- ".repeat(20))).is_some());
    }
}
