//! Structured document / DOM page reader built on native Accessibility (`AXWebArea`
//! on macOS for Safari, Chrome, Arc, Brave, Edge, and Electron apps, with automatic
//! fallback to the frontmost native window).
//!
//! Security boundary: never reads `AXValue` from editable or protected inputs
//! (`AXTextField`, `AXTextArea`, `AXSearchField`, `AXComboBox`, `AXSecureTextField`).
//! Only read-only document text (`AXStaticText`), heading levels, titles, descriptions,
//! and link/document URLs are extracted.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::desktop::{DesktopError, Rect};

pub const DEFAULT_MAX_CHARS: usize = 12_000;
pub const MIN_MAX_CHARS: usize = 200;
pub const MAX_MAX_CHARS: usize = 40_000;
const MAX_WEB_AREA_SEARCH_VISITS: usize = 320;
const MAX_WEB_AREA_SEARCH_DEPTH: usize = 12;
const MAX_DOC_VISITS: usize = 2_500;
const MAX_DOC_DEPTH: usize = 36;
const MAX_CHILDREN_PER_NODE: usize = 128;
const MAX_HEADINGS: usize = 64;
const MAX_LINKS: usize = 160;
const MAX_CONTROLS: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageReadOptions {
    pub max_chars: usize,
    pub include_bounds: bool,
    pub timeout_ms: u64,
}

impl Default for PageReadOptions {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_MAX_CHARS,
            include_bounds: true,
            timeout_ms: 1_200,
        }
    }
}

impl PageReadOptions {
    pub fn normalized(self) -> Self {
        Self {
            max_chars: self.max_chars.clamp(MIN_MAX_CHARS, MAX_MAX_CHARS),
            include_bounds: self.include_bounds,
            timeout_ms: self.timeout_ms.clamp(150, 3_000),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageHeading {
    pub level: u8,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageLink {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageControl {
    pub role: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredPage {
    pub app: String,
    pub window_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `"ax_web_area"` when extracted from a browser/WebView DOM, or `"ax_window"` otherwise.
    pub source: String,
    pub headings: Vec<PageHeading>,
    pub text: String,
    pub links: Vec<PageLink>,
    pub controls: Vec<PageControl>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

/// Platform-neutral accessibility node interface for deterministic page extraction tests.
pub trait PageElement: Sized {
    fn role(&self) -> Option<String>;
    fn is_protected(&self, role: &str) -> bool;
    fn title(&self) -> Option<String>;
    fn description(&self) -> Option<String>;
    /// Read-only text value (invoked ONLY for `AXStaticText` nodes).
    fn static_text_value(&self) -> Option<String>;
    /// Integer value (invoked ONLY for `AXHeading` level `1..=6`).
    fn heading_level(&self) -> Option<u8>;
    fn url(&self) -> Option<String>;
    fn bounds(&self, can_continue: impl FnOnce() -> bool) -> Option<Rect>;
    fn children(&self, limit: usize, can_continue: impl FnMut() -> bool) -> Vec<Self>;
    /// `Some(false)` means a collapsed disclosure/outline. Default `None` is not collapsible.
    fn expanded(&self) -> Option<bool> {
        None
    }
}

/// Read the frontmost browser page or native window as structured text, headings, links, and controls.
pub async fn read_active_page(opts: PageReadOptions) -> Result<StructuredPage, DesktopError> {
    let opts = opts.normalized();
    #[cfg(target_os = "macos")]
    {
        crate::desktop::semantic::ax::read_frontmost_page(opts).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = opts;
        Err(DesktopError::Unavailable(
            "desktop_read_page is currently supported on macOS".into(),
        ))
    }
}

fn clean_inline(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_block_role(role: &str) -> bool {
    matches!(
        role,
        "AXHeading"
            | "AXParagraph"
            | "AXListItem"
            | "AXRow"
            | "AXSection"
            | "AXArticle"
            | "AXLandmarkMain"
            | "AXLandmarkNavigation"
            | "AXBlockquote"
            | "AXTable"
            | "AXCode"
            | "AXPre"
    )
}

fn is_interactive_control_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXTextField"
            | "AXSearchField"
            | "AXTextArea"
            | "AXComboBox"
            | "AXPopUpButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXTab"
            | "AXMenuButton"
    )
}

fn is_editable_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox" | "AXSecureTextField"
    )
}

/// Walk from `window_root` to find the primary `AXWebArea` (for browsers/Electron)
/// or fall back to reading directly from `window_root`, extracting structured DOM content.
pub fn extract_page<E: PageElement>(
    window_root: E,
    app: String,
    window_id: String,
    opts: PageReadOptions,
) -> StructuredPage {
    let opts = opts.normalized();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(opts.timeout_ms);
    let can_continue = || Instant::now() < deadline;

    let window_title = window_root
        .title()
        .map(|s| clean_inline(&s))
        .filter(|s| !s.is_empty());

    // Locate the primary AXWebArea via bounded shallow BFS so we skip
    // browser toolbar/tab/bookmark chrome completely.
    let (doc_root, source) = match find_primary_web_area(window_root, &can_continue) {
        WebAreaLookup::Found(web) => (web, "ax_web_area".to_owned()),
        WebAreaLookup::Fallback(win) => (win, "ax_window".to_owned()),
    };

    let url = doc_root
        .url()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let title = doc_root
        .title()
        .or_else(|| doc_root.description())
        .map(|s| clean_inline(&s))
        .filter(|s| !s.is_empty())
        .or_else(|| window_title.clone());

    let mut acc = PageAccumulator {
        max_chars: opts.max_chars,
        include_bounds: opts.include_bounds,
        headings: Vec::new(),
        text: String::new(),
        links: Vec::new(),
        seen_links: HashSet::new(),
        controls: Vec::new(),
        seen_controls: HashSet::new(),
        visits: 0,
        truncated: false,
    };

    acc.walk(&doc_root, 0, &can_continue);

    StructuredPage {
        app,
        window_id,
        window_title,
        url,
        title,
        source,
        headings: acc.headings,
        text: acc.text.trim().to_owned(),
        links: acc.links,
        controls: acc.controls,
        truncated: acc.truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

enum WebAreaLookup<E> {
    Found(E),
    Fallback(E),
}

fn find_primary_web_area<E: PageElement>(
    window_root: E,
    can_continue: &impl Fn() -> bool,
) -> WebAreaLookup<E> {
    if window_root.role().as_deref() == Some("AXWebArea") {
        return WebAreaLookup::Found(window_root);
    }
    let children = window_root.children(MAX_CHILDREN_PER_NODE, can_continue);
    let mut queue: VecDeque<(usize, E)> = children.into_iter().map(|c| (1usize, c)).collect();
    let mut visits = 0usize;
    let mut best: Option<(u64, E)> = None;

    while let Some((depth, elem)) = queue.pop_front() {
        if !can_continue() || visits >= MAX_WEB_AREA_SEARCH_VISITS {
            break;
        }
        visits += 1;
        let Some(role) = elem.role() else {
            continue;
        };
        if elem.is_protected(&role) {
            continue;
        }
        if role == "AXWebArea" {
            let area = elem
                .bounds(can_continue)
                .map(|r| u64::from(r.width) * u64::from(r.height))
                .unwrap_or(1);
            let has_url = elem.url().is_some_and(|u| !u.trim().is_empty());
            let score = area.saturating_add(if has_url { 1_000_000_000 } else { 0 });
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, elem));
            }
            // Don't descend inside AXWebArea looking for another web area; continue sibling scan briefly.
            if best.as_ref().is_some_and(|(s, _)| *s > 1_000_000_000) {
                break;
            }
            continue;
        }
        // Skip browser toolbars, menus, and leaf controls when hunting for AXWebArea.
        // Keep AXTabGroup traversable because Safari hosts its active AXWebArea inside AXTabGroup.
        if matches!(
            role.as_str(),
            "AXToolbar" | "AXMenuBar" | "AXMenu" | "AXButton" | "AXStaticText"
        ) {
            continue;
        }
        if depth < MAX_WEB_AREA_SEARCH_DEPTH {
            for child in elem.children(64, can_continue) {
                queue.push_back((depth + 1, child));
            }
        }
    }

    match best {
        Some((_, web)) => WebAreaLookup::Found(web),
        None => WebAreaLookup::Fallback(window_root),
    }
}

struct PageAccumulator {
    max_chars: usize,
    include_bounds: bool,
    headings: Vec<PageHeading>,
    text: String,
    links: Vec<PageLink>,
    seen_links: HashSet<(String, Option<String>)>,
    controls: Vec<PageControl>,
    seen_controls: HashSet<(String, String)>,
    visits: usize,
    truncated: bool,
}

impl PageAccumulator {
    fn text_full(&self) -> bool {
        self.text.len() >= self.max_chars
    }

    fn push_newline(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') && !self.text_full() {
            self.text.push('\n');
        }
    }

    fn push_inline_text(&mut self, fragment: &str) {
        let cleaned = clean_inline(fragment);
        if cleaned.is_empty() || self.text_full() {
            return;
        }
        if !self.text.is_empty() && !self.text.ends_with('\n') && !self.text.ends_with(' ') {
            self.text.push(' ');
        }
        let remaining = self.max_chars.saturating_sub(self.text.len());
        if cleaned.len() <= remaining {
            self.text.push_str(&cleaned);
        } else {
            let mut end = remaining;
            while end > 0 && !cleaned.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&cleaned[..end]);
            self.truncated = true;
        }
    }

    fn collect_subtree_text<E: PageElement>(
        &mut self,
        elem: &E,
        depth: usize,
        can_continue: &impl Fn() -> bool,
        out: &mut String,
    ) {
        if depth > 6 || !can_continue() || self.visits >= MAX_DOC_VISITS {
            return;
        }
        self.visits += 1;
        let Some(role) = elem.role() else {
            return;
        };
        if elem.is_protected(&role) || is_editable_role(&role) {
            return;
        }
        if role == "AXStaticText" {
            if let Some(val) = elem.static_text_value().or_else(|| elem.title()) {
                let c = clean_inline(&val);
                if !c.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&c);
                }
            }
            return;
        }
        if let Some(t) = elem.title().filter(|s| !s.trim().is_empty()) {
            let c = clean_inline(&t);
            if !c.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&c);
                return;
            }
        }
        for child in elem.children(32, can_continue) {
            self.collect_subtree_text(&child, depth + 1, can_continue, out);
        }
    }

    fn walk<E: PageElement>(&mut self, elem: &E, depth: usize, can_continue: &impl Fn() -> bool) {
        if !can_continue() {
            self.truncated = true;
            return;
        }
        if depth > MAX_DOC_DEPTH || self.visits >= MAX_DOC_VISITS {
            self.truncated = true;
            return;
        }
        if self.text_full() && self.links.len() >= MAX_LINKS && self.controls.len() >= MAX_CONTROLS
        {
            self.truncated = true;
            return;
        }
        if self.links.len() >= MAX_LINKS
            && self.controls.len() >= MAX_CONTROLS
            && self.headings.len() >= MAX_HEADINGS
        {
            self.truncated = true;
            return;
        }
        self.visits += 1;
        let Some(role) = elem.role() else {
            return;
        };
        if elem.is_protected(&role) {
            return;
        }
        let collapsed = elem.expanded() == Some(false);

        match role.as_str() {
            "AXHeading" => {
                let level = elem.heading_level().unwrap_or(2).clamp(1, 6);
                let mut label = elem
                    .title()
                    .map(|s| clean_inline(&s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                if label.is_empty() {
                    for child in elem.children(24, can_continue) {
                        self.collect_subtree_text(&child, 0, can_continue, &mut label);
                    }
                }
                if !label.is_empty() {
                    if self.headings.len() < MAX_HEADINGS {
                        self.headings.push(PageHeading {
                            level,
                            text: label.clone(),
                        });
                    } else {
                        self.truncated = true;
                    }
                    self.push_newline();
                    let hashes = "#".repeat(level as usize);
                    self.push_inline_text(&format!("{hashes} {label}"));
                    self.push_newline();
                }
                return;
            }
            "AXStaticText" => {
                if let Some(val) = elem.static_text_value().or_else(|| elem.title()) {
                    self.push_inline_text(&val);
                }
                return;
            }
            "AXLink" => {
                let mut label = elem
                    .title()
                    .or_else(|| elem.description())
                    .map(|s| clean_inline(&s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                if label.is_empty() {
                    for child in elem.children(16, can_continue) {
                        self.collect_subtree_text(&child, 0, can_continue, &mut label);
                    }
                }
                if !label.is_empty() {
                    self.push_inline_text(&label);
                    if self.links.len() < MAX_LINKS {
                        let url = elem
                            .url()
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        let key = (label.clone(), url.clone());
                        if self.seen_links.insert(key) {
                            let bounds = self
                                .include_bounds
                                .then(|| elem.bounds(can_continue))
                                .flatten();
                            self.links.push(PageLink {
                                text: label,
                                url,
                                bounds,
                            });
                        }
                    } else {
                        self.truncated = true;
                    }
                }
                return;
            }
            r if is_interactive_control_role(r) => {
                // Never read AXValue from editable controls; only label metadata (title/description).
                let label = elem
                    .title()
                    .or_else(|| elem.description())
                    .map(|s| clean_inline(&s))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default();
                if !label.is_empty() {
                    if self.controls.len() < MAX_CONTROLS {
                        let key = (role.clone(), label.clone());
                        if self.seen_controls.insert(key) {
                            let bounds = self
                                .include_bounds
                                .then(|| elem.bounds(can_continue))
                                .flatten();
                            self.controls.push(PageControl {
                                role: role.clone(),
                                label,
                                bounds,
                            });
                        }
                    } else {
                        self.truncated = true;
                    }
                }
                if is_editable_role(r) {
                    return;
                }
            }
            _ => {}
        }

        if collapsed {
            self.truncated = true;
            return;
        }

        let block = is_block_role(&role);
        if block {
            self.push_newline();
        }
        let children = elem.children(MAX_CHILDREN_PER_NODE, can_continue);
        if children.len() >= MAX_CHILDREN_PER_NODE {
            self.truncated = true;
        }
        for child in children {
            if !can_continue() {
                self.truncated = true;
                break;
            }
            self.walk(&child, depth + 1, can_continue);
        }
        if block {
            self.push_newline();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct FakeElement {
        role: String,
        protected: bool,
        title: Option<String>,
        description: Option<String>,
        value: Option<String>,
        heading_level: Option<u8>,
        url: Option<String>,
        bounds: Option<Rect>,
        expanded: Option<bool>,
        children: Vec<FakeElement>,
    }

    impl PageElement for FakeElement {
        fn role(&self) -> Option<String> {
            Some(self.role.clone())
        }
        fn is_protected(&self, _role: &str) -> bool {
            self.protected
        }
        fn title(&self) -> Option<String> {
            self.title.clone()
        }
        fn description(&self) -> Option<String> {
            self.description.clone()
        }
        fn static_text_value(&self) -> Option<String> {
            self.value.clone()
        }
        fn heading_level(&self) -> Option<u8> {
            self.heading_level
        }
        fn url(&self) -> Option<String> {
            self.url.clone()
        }
        fn bounds(&self, _can_continue: impl FnOnce() -> bool) -> Option<Rect> {
            self.bounds
        }
        fn children(&self, limit: usize, _can_continue: impl FnMut() -> bool) -> Vec<Self> {
            self.children.iter().take(limit).cloned().collect()
        }
        fn expanded(&self) -> Option<bool> {
            self.expanded
        }
    }

    fn elem(role: &str) -> FakeElement {
        FakeElement {
            role: role.into(),
            ..Default::default()
        }
    }

    #[test]
    fn extracts_web_area_dom_skipping_browser_chrome_and_protecting_inputs() {
        let toolbar = FakeElement {
            children: vec![FakeElement {
                title: Some("Back".into()),
                ..elem("AXButton")
            }],
            ..elem("AXToolbar")
        };

        let h1 = FakeElement {
            heading_level: Some(1),
            children: vec![FakeElement {
                value: Some("Boards".into()),
                ..elem("AXStaticText")
            }],
            ..elem("AXHeading")
        };
        let para = FakeElement {
            children: vec![FakeElement {
                value: Some("Organize tasks into columns and filter by status.".into()),
                ..elem("AXStaticText")
            }],
            ..elem("AXParagraph")
        };
        let link = FakeElement {
            url: Some("https://tuile.dev/docs/inbox/".into()),
            bounds: Some(Rect {
                x: 120,
                y: 340,
                width: 90,
                height: 22,
            }),
            children: vec![FakeElement {
                value: Some("Inbox guide".into()),
                ..elem("AXStaticText")
            }],
            ..elem("AXLink")
        };
        let search = FakeElement {
            description: Some("Search docs".into()),
            // Editable input value must NEVER appear in extracted page text!
            value: Some("SECRET_USER_INPUT".into()),
            bounds: Some(Rect {
                x: 800,
                y: 70,
                width: 220,
                height: 30,
            }),
            ..elem("AXSearchField")
        };
        let secret = FakeElement {
            protected: true,
            value: Some("SUPER_SECRET_PASSWORD".into()),
            ..elem("AXSecureTextField")
        };

        let web_area = FakeElement {
            url: Some("https://tuile.dev/docs/boards/".into()),
            title: Some("Boards — Tuile Docs".into()),
            bounds: Some(Rect {
                x: 0,
                y: 80,
                width: 1280,
                height: 720,
            }),
            children: vec![h1, para, link, search, secret],
            ..elem("AXWebArea")
        };

        let browser_window = FakeElement {
            title: Some("Boards — Tuile Docs - Google Chrome".into()),
            children: vec![
                toolbar,
                FakeElement {
                    children: vec![web_area],
                    ..elem("AXScrollArea")
                },
            ],
            ..elem("AXWindow")
        };

        let page = extract_page(
            browser_window,
            "Google Chrome".into(),
            "42".into(),
            PageReadOptions::default(),
        );

        assert_eq!(page.source, "ax_web_area");
        assert_eq!(page.url.as_deref(), Some("https://tuile.dev/docs/boards/"));
        assert_eq!(page.title.as_deref(), Some("Boards — Tuile Docs"));
        assert_eq!(
            page.headings,
            vec![PageHeading {
                level: 1,
                text: "Boards".into()
            }]
        );
        assert!(page.text.contains("# Boards"));
        assert!(
            page.text
                .contains("Organize tasks into columns and filter by status.")
        );
        assert!(!page.text.contains("SECRET_USER_INPUT"));
        assert!(!page.text.contains("SUPER_SECRET_PASSWORD"));
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].text, "Inbox guide");
        assert_eq!(
            page.links[0].url.as_deref(),
            Some("https://tuile.dev/docs/inbox/")
        );
        assert_eq!(page.controls.len(), 1);
        assert_eq!(page.controls[0].label, "Search docs");
        // Browser toolbar "Back" button was cleanly skipped by targeting AXWebArea directly.
        assert!(!page.controls.iter().any(|c| c.label == "Back"));
    }

    #[test]
    fn falls_back_to_native_window_and_respects_max_chars() {
        let native_win = FakeElement {
            title: Some("Release Notes".into()),
            children: vec![FakeElement {
                value: Some("word ".repeat(120)),
                ..elem("AXStaticText")
            }],
            ..elem("AXWindow")
        };
        let page = extract_page(
            native_win,
            "Notes".into(),
            "9".into(),
            PageReadOptions {
                max_chars: 250,
                include_bounds: false,
                timeout_ms: 1_000,
            },
        );
        assert_eq!(page.source, "ax_window");
        assert!(page.truncated);
        assert!(page.text.len() <= 250);
    }

    #[test]
    fn finds_safari_web_area_nested_inside_tab_group() {
        let safari_window = FakeElement {
            title: Some("Boards — Safari".into()),
            children: vec![FakeElement {
                children: vec![FakeElement {
                    children: vec![FakeElement {
                        children: vec![FakeElement {
                            url: Some("https://tuile.dev/docs/boards/".into()),
                            title: Some("Boards".into()),
                            bounds: Some(Rect {
                                x: 0,
                                y: 90,
                                width: 1400,
                                height: 850,
                            }),
                            children: vec![FakeElement {
                                value: Some("Visual boards inside Safari AXTabGroup.".into()),
                                ..elem("AXStaticText")
                            }],
                            ..elem("AXWebArea")
                        }],
                        ..elem("AXScrollArea")
                    }],
                    ..elem("AXTabGroup")
                }],
                ..elem("AXSplitGroup")
            }],
            ..elem("AXWindow")
        };

        let page = extract_page(
            safari_window,
            "Safari".into(),
            "77".into(),
            PageReadOptions::default(),
        );
        assert_eq!(page.source, "ax_web_area");
        assert_eq!(page.url.as_deref(), Some("https://tuile.dev/docs/boards/"));
        assert!(
            page.text
                .contains("Visual boards inside Safari AXTabGroup.")
        );
    }

    #[test]
    fn extra_links_beyond_cap_set_truncated() {
        let groups: Vec<FakeElement> = (0..12)
            .map(|g| FakeElement {
                children: (0..20)
                    .map(|i| FakeElement {
                        title: Some(format!("Link {g}-{i}")),
                        url: Some(format!("https://example.test/{g}/{i}")),
                        ..elem("AXLink")
                    })
                    .collect(),
                ..elem("AXGroup")
            })
            .collect();
        let page = extract_page(
            FakeElement {
                children: groups,
                ..elem("AXWebArea")
            },
            "Safari".into(),
            "1".into(),
            PageReadOptions {
                max_chars: 40_000,
                include_bounds: false,
                timeout_ms: 3_000,
            },
        );
        assert_eq!(page.links.len(), MAX_LINKS);
        assert!(page.truncated, "hitting the link cap must set truncated");
        assert!(page.text.contains("Link 0-0"));
        assert!(page.text.contains("Link 8-0"));
    }

    #[test]
    fn collapsed_disclosure_sets_truncated_and_skips_hidden_links() {
        let collapsed = FakeElement {
            title: Some("More from this site".into()),
            expanded: Some(false),
            children: vec![FakeElement {
                title: Some("Hidden article".into()),
                url: Some("https://example.test/hidden".into()),
                ..elem("AXLink")
            }],
            ..elem("AXGroup")
        };
        let page = extract_page(
            FakeElement {
                children: vec![
                    FakeElement {
                        title: Some("Visible article".into()),
                        url: Some("https://example.test/visible".into()),
                        ..elem("AXLink")
                    },
                    collapsed,
                ],
                ..elem("AXWebArea")
            },
            "Safari".into(),
            "1".into(),
            PageReadOptions::default(),
        );
        assert!(page.truncated);
        assert_eq!(page.links.len(), 1);
        assert_eq!(page.links[0].text, "Visible article");
        assert!(!page.text.contains("Hidden article"));
    }
}
