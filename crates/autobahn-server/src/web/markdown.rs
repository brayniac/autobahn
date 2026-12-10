//! Markdown to HTML for the web UI. Task bodies, handoffs and docs are written
//! by agents and, through held actors, by people the owner did not vet, so
//! the output must not carry markup from the source:
//!
//! - raw HTML (block and inline) is emitted as escaped text;
//! - a link whose URL has a scheme other than http, https or mailto (for
//!   example `javascript:` or `data:`) gets `#` as its target;
//! - an image is emitted as a link to its URL, so a page never loads a
//!   remote resource.

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

/// Render `src` as HTML that is safe to insert into a page.
pub fn render(src: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(src, opts).map(|ev| match ev {
        Event::Html(s) | Event::InlineHtml(s) => Event::Text(s),
        Event::Start(Tag::HtmlBlock) => Event::Start(Tag::Paragraph),
        Event::End(TagEnd::HtmlBlock) => Event::End(TagEnd::Paragraph),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            dest_url,
            title,
            id,
            ..
        }) => Event::Start(Tag::Link {
            link_type: LinkType::Inline,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::End(TagEnd::Image) => Event::End(TagEnd::Link),
        other => other,
    });
    let mut out = String::with_capacity(src.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

/// `url` if it is relative, a fragment, or uses http, https or mailto;
/// otherwise `#`.
fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    // Browsers drop ASCII whitespace and control characters inside a scheme,
    // so "java\tscript:" is javascript:. Judge the URL with them removed.
    let compact: String = url
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
        .collect::<String>()
        .to_ascii_lowercase();
    let scheme_end = compact.find(':');
    let path_start = compact.find(['/', '?', '#']);
    let has_scheme = match (scheme_end, path_start) {
        (Some(c), Some(p)) => c < p,
        (Some(_), None) => true,
        (None, _) => false,
    };
    if !has_scheme
        || compact.starts_with("http:")
        || compact.starts_with("https:")
        || compact.starts_with("mailto:")
    {
        url
    } else {
        CowStr::Borrowed("#")
    }
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn raw_html_is_escaped() {
        let out = render("<script>alert(1)</script>\n\ntext <img src=x onerror=alert(2)> more");
        assert!(!out.contains("<script"), "{out}");
        assert!(!out.contains("<img"), "{out}");
        assert!(
            out.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
            "{out}"
        );
        assert!(out.contains("&lt;img src=x onerror=alert(2)&gt;"), "{out}");
    }

    #[test]
    fn unsafe_link_schemes_are_neutralised() {
        for src in [
            "[x](javascript:alert(1))",
            "[x](JavaScript:alert(1))",
            "[x](<java\tscript:alert(1)>)",
            "[x](data:text/html,hi)",
            "[x](vbscript:msgbox)",
        ] {
            let out = render(src);
            assert!(out.contains("href=\"#\""), "{src} -> {out}");
            assert!(!out.to_lowercase().contains("script:"), "{src} -> {out}");
        }
    }

    #[test]
    fn ordinary_links_are_kept() {
        for (src, href) in [
            (
                "[x](https://example.com/a?b=c)",
                "https://example.com/a?b=c",
            ),
            ("[x](http://example.com)", "http://example.com"),
            ("[x](mailto:a@example.com)", "mailto:a@example.com"),
            ("[x](/t/AB-1)", "/t/AB-1"),
            ("[x](docs/a:b)", "docs/a:b"),
            ("[x](#sec)", "#sec"),
        ] {
            let out = render(src);
            assert!(out.contains(&format!("href=\"{href}\"")), "{src} -> {out}");
        }
    }

    #[test]
    fn images_become_links() {
        let out = render("![alt text](https://example.com/p.png)");
        assert!(!out.contains("<img"), "{out}");
        assert!(
            out.contains("<a href=\"https://example.com/p.png\">alt text</a>"),
            "{out}"
        );
    }

    #[test]
    fn markdown_structure_renders() {
        let out = render("# Goal\n\n- a\n- b\n\n`code` and **bold**\n\n| h |\n|---|\n| c |\n");
        for want in [
            "<h1>Goal</h1>",
            "<li>a</li>",
            "<code>code</code>",
            "<strong>bold</strong>",
            "<table>",
        ] {
            assert!(out.contains(want), "{want} missing: {out}");
        }
    }
}
