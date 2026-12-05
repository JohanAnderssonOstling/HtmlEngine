//! Readable blocks addressed by DOM and glyph array indices.
use super::RenderAddressingView;
use crate::layout_model::InlineItemKind;
use html_dom::{DomNodeId, ElementRef, element_is_note_reference, element_is_note_target};
use html_text::TextStructure;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

pub use html_engine_model::ReadingTarget;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadingFragment {
    pub text: String,
    pub target: ReadingTarget,
}

/// Bounded visible text whose source glyph mapping stays inside the engine.
struct ReadingWindow {
    text: String,
    target: ReadingTarget,
    positions: Vec<Option<u32>>,
    next: Option<u32>,
}

impl ReadingWindow {
    fn resolve(mut self, span: Range<usize>) -> Option<(ReadingFragment, Option<u32>)> {
        if span.is_empty() || self.text.get(span.clone()).is_none() {
            return None;
        }
        let mut next = None;
        for ((offset, character), &glyph) in self.text.char_indices().zip(&self.positions) {
            if span.contains(&offset)
                && let Some(glyph) = glyph
            {
                match self.target.glyph_ranges.last_mut() {
                    Some(range) if range.end == glyph => range.end = glyph + 1,
                    _ => self.target.glyph_ranges.push(glyph..glyph + 1),
                }
            }
            if offset >= span.end && !character.is_whitespace() {
                next = glyph;
                break;
            }
        }
        self.text.truncate(span.end);
        self.text.drain(..span.start);
        Some((
            ReadingFragment {
                text: self.text,
                target: self.target,
            },
            next.or(self.next),
        ))
    }
}

pub struct ReadingStream {
    items: Vec<ReadingTarget>,
    start: usize,
    cursor: u32,
    next_marker: u64,
    chunks: BTreeMap<u64, ReadingTarget>,
}

impl ReadingStream {
    pub fn len(&self) -> usize {
        self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    pub fn start(&self) -> (usize, u32) {
        (self.start, self.cursor)
    }
    pub fn target(&self, index: usize) -> Option<&ReadingTarget> {
        self.items.get(index)
    }

    pub fn discard_chunks(&mut self) {
        self.chunks.clear();
    }

    /// Extract and register a selected chunk without exposing glyph coordinates
    /// or requiring the host to coordinate text windows and highlight handles.
    pub fn read_chunk(
        &mut self,
        view: RenderAddressingView<'_>,
        index: usize,
        start: u32,
        max_chars: usize,
        select: impl FnOnce(&str) -> Option<Range<usize>>,
    ) -> Option<(String, u64, Option<u32>)> {
        let (fragment, next) = view.reading_chunk(self.target(index)?, start, max_chars, select)?;
        let marker = self.next_marker;
        self.next_marker += 1;
        self.chunks.insert(marker, fragment.target);
        Some((fragment.text, marker, next))
    }

    /// Retain the current highlight and outstanding read-ahead, retiring older
    /// markers once playback reaches this chunk.
    pub fn follow(&mut self, marker: u64) -> Option<ReadingTarget> {
        let target = self.chunks.get(&marker)?.clone();
        self.chunks = self.chunks.split_off(&marker);
        Some(target)
    }
}

/// Fragments up to a caller-supplied page boundary, adjusted so spoken words
/// remain whole. `next` is the start of the next request in this document.
pub struct ReadingPage {
    pub fragments: Vec<ReadingFragment>,
    pub next: u32,
}

impl<'a> RenderAddressingView<'a> {
    /// Index and filter blocks without copying their text, then resolve the
    /// starting item after filtering so a mid-block cursor is preserved.
    pub fn reading_stream(
        self,
        cursor: u32,
        mut include: impl FnMut(&ReadingTarget) -> bool,
    ) -> ReadingStream {
        let mut items = self.reading_targets_in(0..u32::MAX);
        items.retain(|item| include(item));
        let start = items
            .iter()
            .position(|item| item.glyph_ranges.iter().any(|range| range.end > cursor))
            .unwrap_or(items.len());
        ReadingStream {
            items,
            start,
            cursor,
            next_marker: 0,
            chunks: BTreeMap::new(),
        }
    }

    pub fn reading_page(self, interval: Range<u32>, page_end: u32) -> ReadingPage {
        let next = if interval.is_empty() {
            interval.start
        } else if page_end >= interval.end {
            interval.end
        } else {
            self.reading_boundary_after_word(page_end)
                .min(interval.end)
                .max(interval.start)
        };
        let fragments = if next > interval.start {
            self.reading_fragments_in(interval.start..next)
        } else {
            Vec::new()
        };
        ReadingPage { fragments, next }
    }

    /// Index readable items without copying chapter text or consulting pagination.
    pub fn reading_targets_in(self, interval: Range<u32>) -> Vec<ReadingTarget> {
        let value = self;
        let (start, end) = (interval.start, interval.end);
        let document = value.doc.document();
        let boxes = value.doc.render_view(value.glyph_metrics).boxes();
        // Explicit references also identify note bodies without EPUB/ARIA
        // attributes. Only local fragments belong to this document.
        let note_ids: HashSet<_> = document
            .node_ids()
            .filter_map(|node| document.try_element_ref(node))
            .filter(|element| {
                element_is_note_reference(*element)
                    || element.attr("class").is_some_and(note_reference_class)
            })
            .filter_map(|element| element.attr("href").and_then(|href| href.strip_prefix('#')))
            .filter(|id| !id.is_empty())
            .collect();
        let mut rendered = HashMap::<DomNodeId, Vec<Range<u32>>>::new();
        for run in (value.doc.render_view(value.glyph_metrics).text()).visible_source_runs() {
            let glyphs = run.glyphs();
            if glyphs.end <= start
                || glyphs.start >= end
                || (boxes)
                    .ancestors(run.box_id())
                    .any(|index| boxes.is_table(index))
            {
                continue;
            }
            if let Some(node) = run.dom_text_node() {
                rendered
                    .entry(node)
                    .or_default()
                    .push(glyphs.start.max(start)..glyphs.end.min(end));
            }
        }
        let mut targets = Vec::<ReadingTarget>::new();
        for node in document.node_ids() {
            let Some(text) = document.try_text_ref(node) else {
                continue;
            };
            let Some(glyph_ranges) = rendered.remove(&node) else {
                continue;
            };
            let mut owner = None;
            let mut excluded = false;
            for ancestor in document.dom_ancestors(node) {
                let Some(element) = document.try_element_ref(ancestor) else {
                    break;
                };
                if excluded_element(element)
                    || element.attr("id").is_some_and(|id| note_ids.contains(id))
                {
                    excluded = true;
                    break;
                }
                if owner.is_none() && block_element(element.tag()) {
                    owner = Some(ancestor);
                }
            }
            if excluded {
                continue;
            }
            let Some(owner) = owner else { continue };
            let value = text.text().trim();
            if value.starts_with("https://")
                || value.starts_with("http://")
                || value.starts_with("www.")
            {
                continue;
            }
            if let Some(target) = targets
                .last_mut()
                .filter(|target| target.element() == owner)
            {
                target.glyph_ranges.extend(glyph_ranges);
            } else {
                targets.push(ReadingTarget::new(owner, glyph_ranges));
            }
        }
        targets
    }

    /// Materialize only the requested item's normalized visible text.
    pub fn reading_text(self, target: &ReadingTarget) -> String {
        self.reading_characters_from(target, 0)
            .map(|(character, _)| character)
            .collect()
    }

    /// Returns non-overlapping readable blocks in source order. `start` clips
    /// the first block to a current layout position, including mid-paragraph
    /// page starts. Inline markup remains inside its owning block.
    pub fn reading_fragments(self, start: u32) -> Vec<ReadingFragment> {
        self.reading_fragments_in(start..u32::MAX)
    }

    pub(crate) fn reading_fragments_in(self, interval: Range<u32>) -> Vec<ReadingFragment> {
        self.reading_targets_in(interval)
            .into_iter()
            .filter_map(|target| {
                let text = self.reading_text(&target);
                (!text.is_empty()).then_some(ReadingFragment { text, target })
            })
            .collect()
    }

    pub(crate) fn reading_boundary_after_word(self, mut boundary: u32) -> u32 {
        let text = self.doc.render_view(self.glyph_metrics).text();
        let character = |index: u32| text.character_at(index as usize);
        let limit = self
            .reading_separators()
            .find(|&separator| separator >= boundary)
            .unwrap_or(u32::MAX);
        if boundary > 0
            && character(boundary - 1).is_some_and(char::is_alphanumeric)
            && character(boundary).is_some_and(char::is_alphanumeric)
        {
            while boundary < limit && character(boundary).is_some_and(|ch| !ch.is_whitespace()) {
                boundary += 1;
            }
        }
        while boundary < limit && character(boundary).is_some_and(char::is_whitespace) {
            boundary += 1;
        }
        boundary
    }
}

impl RenderAddressingView<'_> {
    /// Extract at most `max_chars + 1` normalized characters, retaining glyph
    /// addressing and the following source cursor for later span resolution.
    fn reading_window(
        self,
        target: &ReadingTarget,
        start: u32,
        max_chars: usize,
    ) -> ReadingWindow {
        let mut characters = self.reading_characters_from(target, start);
        let mut text = String::new();
        let positions = characters
            .by_ref()
            .take(max_chars.max(1).saturating_add(1))
            .map(|(character, glyph)| {
                text.push(character);
                glyph
            })
            .collect();
        let next = characters
            .find(|(character, _)| !character.is_whitespace())
            .and_then(|(_, glyph)| glyph);
        ReadingWindow {
            text,
            target: target.with_glyph_ranges(Vec::new()),
            positions,
            next,
        }
    }

    /// Select one bounded text span and resolve its glyph ranges.
    pub fn reading_chunk(
        self,
        target: &ReadingTarget,
        start: u32,
        max_chars: usize,
        select: impl FnOnce(&str) -> Option<Range<usize>>,
    ) -> Option<(ReadingFragment, Option<u32>)> {
        let window = self.reading_window(target, start, max_chars);
        let span = select(&window.text)?;
        window.resolve(span)
    }

    fn reading_characters_from<'a>(
        self,
        target: &'a ReadingTarget,
        start: u32,
    ) -> impl Iterator<Item = (char, Option<u32>)> + 'a
    where
        Self: 'a,
    {
        let text = self.doc.render_view(self.glyph_metrics).text();
        let mut started = false;
        let mut pending_space = None;
        let mut separators = self
            .reading_separators()
            .skip_while(move |&index| index < start)
            .peekable();
        target
            .glyph_ranges
            .iter()
            .flat_map(move |range| range.start.max(start)..range.end)
            .flat_map(move |index| {
                while separators
                    .peek()
                    .is_some_and(|&separator| separator <= index)
                {
                    separators.next();
                    if started {
                        // A structural space has no source glyph to highlight.
                        pending_space = Some(None);
                    }
                }
                let character = text.character_at(index as usize);
                match character {
                    Some(character) if character.is_whitespace() => {
                        pending_space = Some(Some(index));
                        [None, None]
                    }
                    Some(character) => {
                        let space = pending_space
                            .take()
                            .filter(|_| started)
                            .map(|glyph| (' ', glyph));
                        started = true;
                        [space, Some((character, Some(index)))]
                    }
                    None => [None, None],
                }
            })
            .flatten()
    }

    /// Glyph boundaries separating inline text contexts or explicit line
    /// breaks. This scans run metadata lazily and never copies chapter text.
    fn reading_separators(self) -> impl Iterator<Item = u32> {
        let tree = self.doc.inputs.layout_tree;
        let mut previous_context = None;
        let mut explicit_break = false;
        self.doc
            .inputs
            .text
            .content()
            .inline_items()
            .iter()
            .filter_map(move |item| {
                let Some(text) = item.text_run() else {
                    if matches!(item.kind, InlineItemKind::Break { .. }) {
                        explicit_break = true;
                    }
                    return None;
                };
                let glyphs = text.glyphs;
                if glyphs.is_empty() {
                    return None;
                }
                let context = tree.flow_root(item.box_idx as usize);
                let separate =
                    explicit_break || previous_context.is_some_and(|previous| previous != context);
                previous_context = Some(context);
                explicit_break = false;
                separate.then_some(glyphs.start)
            })
    }
}

fn block_element(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "blockquote"
            | "pre"
            | "div"
            | "section"
            | "article"
            | "body"
    )
}

fn note_reference_class(classes: &str) -> bool {
    classes
        .split_ascii_whitespace()
        .any(note_reference_class_token)
}

fn note_reference_class_token(class: &str) -> bool {
    ["noteref", "footnote-ref", "footnote-reference", "fnanchor"]
        .iter()
        .any(|name| class.eq_ignore_ascii_case(name))
}

fn note_class(classes: &str) -> bool {
    classes.split_ascii_whitespace().any(|class| {
        note_reference_class_token(class)
            || [
                "footnote",
                "footnotes",
                "endnote",
                "endnotes",
                "rearnote",
                "rearnotes",
            ]
            .iter()
            .any(|name| class.eq_ignore_ascii_case(name))
    })
}

fn excluded_element(element: ElementRef<'_>) -> bool {
    matches!(
        element.tag(),
        "table" | "nav" | "script" | "style" | "head" | "template" | "noscript"
    ) || element.attr("class").is_some_and(note_class)
        || element_is_note_target(element)
        || element_is_note_reference(element)
        || element.attr("hidden").is_some()
        || element
            .attr("aria-hidden")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        || element.aria_roles().any(|role| {
            matches!(
                role,
                "doc-toc" | "doc-endnotes" | "doc-backlink" | "navigation"
            )
        })
        || element.epub_types().any(|kind| {
            matches!(
                kind,
                "toc" | "landmarks" | "page-list" | "endnotes" | "rearnotes" | "backlink"
            )
        })
}
