//! Static guard for the site's in-page links, ported from
//! `tests/www-anchors.test.ts`.
//!
//! PR #779 put PhantomTools in the header nav as `<a href="#phantomtools">`
//! but rendered the section as `<section class="phantomtools">` with no id, so
//! the nav item jumped nowhere. Nothing else caught it: the page returns 200,
//! the markup parses, and the anchor only rots at click time in a browser.
//! This guard asserts the invariant instead — every `href="#fragment"` on the
//! page resolves to an element carrying that id.

use phantomyard_guards::read;
use regex::Regex;
use std::collections::BTreeSet;

fn collapse(html: &str) -> String {
    Regex::new(r"\s+")
        .unwrap()
        .replace_all(html, " ")
        .to_string()
}

#[test]
fn every_href_fragment_resolves_to_an_element_with_that_id() {
    let page = collapse(&read("www/index.html"));
    let fragments: BTreeSet<String> = Regex::new(r##"href="#([^"]*)""##)
        .unwrap()
        .captures_iter(&page)
        .map(|m| m[1].to_string())
        .collect();
    let ids: BTreeSet<String> = Regex::new(r#"\bid="([^"]*)""#)
        .unwrap()
        .captures_iter(&page)
        .map(|m| m[1].to_string())
        .collect();
    let dead: Vec<&String> = fragments
        .iter()
        .filter(|f| !f.is_empty() && !ids.contains(*f))
        .collect();
    assert!(dead.is_empty(), "dead in-page links: {dead:?}");
}

#[test]
fn the_header_navs_phantomtools_link_lands_on_the_phantomtools_section() {
    let page = collapse(&read("www/index.html"));
    assert!(page.contains(r##"<a href="#phantomtools">PhantomTools</a>"##));
    assert!(page.contains(r##"<section class="phantomtools" id="phantomtools">"##));
}
