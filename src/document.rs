use dashmap::DashMap;
use std::sync::{Arc, OnceLock};
use thiserror::Error;
use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent, Url};

use crate::analysis::model::DocumentIndex;
use crate::analysis::parser::parse_document;
use crate::analysis::syntax::ends_with_line_continuation;

/// Errors related to document management and synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DocumentError {
    /// Document was not found in the manager.
    #[error("document not found: {0}")]
    NotFound(Url),
    /// Invalid range specified for replacement.
    #[error("invalid range {0:?}")]
    InvalidRange(Range),
    /// Outdated document version received.
    #[error("outdated version received: current {current}, received {received}")]
    OutdatedVersion { current: i32, received: i32 },
}

/// Represents the in-memory state of an open document.
#[derive(Debug, Clone)]
pub struct DocumentState {
    uri: Url,
    version: i32,
    text: String,
    index_cache: Arc<OnceLock<Arc<DocumentIndex>>>,
}

impl PartialEq for DocumentState {
    fn eq(&self, other: &Self) -> bool {
        self.uri == other.uri && self.version == other.version && self.text == other.text
    }
}

impl Eq for DocumentState {}

impl DocumentState {
    /// Creates a new document state.
    pub fn new(uri: Url, version: i32, text: String) -> Self {
        Self {
            uri,
            version,
            text,
            index_cache: Arc::new(OnceLock::new()),
        }
    }

    /// Returns the URI of the document.
    pub fn uri(&self) -> &Url {
        &self.uri
    }

    /// Returns the current version of the document.
    pub fn version(&self) -> i32 {
        self.version
    }

    /// Returns the current text content of the document.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the lazily parsed and cached `DocumentIndex` for the current document version.
    pub fn index(&self) -> Arc<DocumentIndex> {
        Arc::clone(self.index_cache.get_or_init(|| {
            #[cfg(test)]
            run_on_index_parse_hook();
            Arc::new(parse_document(&self.text))
        }))
    }

    /// Safely applies incremental or full synchronization changes to the document text.
    ///
    /// Changes are validated and applied atomically: if any change fails (e.g. invalid range),
    /// the document state is left unmodified.
    pub fn apply_changes(
        &mut self,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> Result<(), DocumentError> {
        if version < self.version {
            return Err(DocumentError::OutdatedVersion {
                current: self.version,
                received: version,
            });
        }

        let mut new_text = self.text.clone();
        for change in changes {
            if let Some(range) = change.range {
                let byte_range = resolve_change_byte_range(&new_text, range)
                    .ok_or(DocumentError::InvalidRange(range))?;
                new_text.replace_range(byte_range, &change.text);
            } else {
                new_text = change.text;
            }
        }

        self.text = new_text;
        self.version = version;
        self.index_cache = Arc::new(OnceLock::new());
        Ok(())
    }

    /// Retrieves the text on the line of `position` from the start of the line up to `position`,
    /// joining any preceding backslash-continued lines.
    pub fn get_line_prefix(&self, position: Position) -> Option<String> {
        line_prefix_at(&self.text, position)
    }
}

fn rfind_newline(bytes: &[u8]) -> Option<usize> {
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] == b'\n' {
            return Some(i);
        }
    }
    None
}

fn line_prefix_current_segment(text: &str, position: Position) -> Option<(usize, &str)> {
    let offset = position_to_byte_offset(text, position)?;
    let line_start = rfind_newline(&text.as_bytes()[..offset]).map_or(0, |i| i + 1);
    Some((line_start, &text[line_start..offset]))
}

fn prev_continued_line_segment(text: &str, line_start: usize) -> Option<(usize, &str)> {
    if line_start == 0 {
        return None;
    }
    let prev_newline_idx = line_start - 1;
    let prev_line_start = rfind_newline(&text.as_bytes()[..prev_newline_idx]).map_or(0, |i| i + 1);
    let prev_line_raw = &text[prev_line_start..prev_newline_idx];
    if ends_with_line_continuation(prev_line_raw) {
        let prev_line = prev_line_raw.strip_suffix('\r').unwrap_or(prev_line_raw);
        Some((prev_line_start, &prev_line[..prev_line.len() - 1]))
    } else {
        None
    }
}

fn line_prefix_at(text: &str, position: Position) -> Option<String> {
    let (line_start, current_segment) = line_prefix_current_segment(text, position)?;

    let mut segments: Vec<&str> = Vec::new();
    let mut scan_end = line_start;
    while let Some((prev_line_start, prev_seg)) = prev_continued_line_segment(text, scan_end) {
        segments.push(prev_seg);
        scan_end = prev_line_start;
    }

    if segments.is_empty() {
        return Some(current_segment.to_string());
    }

    segments.reverse();
    let total_len: usize = segments.iter().map(|s| s.len()).sum::<usize>() + current_segment.len();
    let mut joined = String::with_capacity(total_len);
    for seg in segments {
        joined.push_str(seg);
    }
    joined.push_str(current_segment);
    Some(joined)
}

/// Thread-safe manager for all open documents.
#[derive(Debug, Default, Clone)]
pub struct DocumentManager {
    documents: Arc<DashMap<Url, DocumentState>>,
}

impl DocumentManager {
    /// Creates a new, empty document manager.
    pub fn new() -> Self {
        Self {
            documents: Arc::new(DashMap::new()),
        }
    }

    /// Opens or registers a document with its initial content and version.
    pub fn open(&self, uri: Url, version: i32, text: String) {
        self.documents
            .insert(uri.clone(), DocumentState::new(uri, version, text));
    }

    /// Safely applies changes to an existing document.
    pub fn apply_changes(
        &self,
        uri: &Url,
        version: i32,
        changes: Vec<TextDocumentContentChangeEvent>,
    ) -> Result<(), DocumentError> {
        let mut doc = self
            .documents
            .get_mut(uri)
            .ok_or_else(|| DocumentError::NotFound(uri.clone()))?;
        doc.apply_changes(version, changes)
    }

    /// Closes a document and removes it from in-memory tracking.
    pub fn close(&self, uri: &Url) -> Option<DocumentState> {
        self.documents.remove(uri).map(|(_, doc)| doc)
    }

    /// Gets a read reference to a document's state.
    pub fn get(&self, uri: &Url) -> Option<dashmap::mapref::one::Ref<'_, Url, DocumentState>> {
        self.documents.get(uri)
    }

    /// Gets a mutable reference to a document's state.
    pub fn get_mut(
        &self,
        uri: &Url,
    ) -> Option<dashmap::mapref::one::RefMut<'_, Url, DocumentState>> {
        self.documents.get_mut(uri)
    }

    /// Returns the text content of a document if it is open.
    pub fn get_content(&self, uri: &Url) -> Option<String> {
        self.documents.get(uri).map(|doc| doc.text().to_string())
    }

    /// Returns the cached `DocumentIndex` of a document if it is open.
    pub fn get_index(&self, uri: &Url) -> Option<Arc<DocumentIndex>> {
        let doc = self.documents.get(uri).map(|doc| doc.clone())?;
        Some(doc.index())
    }

    /// Retrieves the line prefix at a given position for a document.
    pub fn get_line_prefix(&self, uri: &Url, position: Position) -> Option<String> {
        self.documents
            .get(uri)
            .and_then(|doc| doc.get_line_prefix(position))
    }

    /// Checks if a document is currently open.
    pub fn contains(&self, uri: &Url) -> bool {
        self.documents.contains_key(uri)
    }

    /// Returns the number of open documents.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Returns true if no documents are open.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Returns an iterator over all open documents.
    pub fn iter(&self) -> dashmap::iter::Iter<'_, Url, DocumentState> {
        self.documents.iter()
    }
}

/// Resolves an LSP `Range` to a validated byte range within `text`.
///
/// Rejects inverted ranges (`range.start > range.end`) before resolving positions so
/// end-of-line or mid-surrogate clamping cannot collapse an inverted range into an empty edit.
fn resolve_change_byte_range(text: &str, range: Range) -> Option<std::ops::Range<usize>> {
    if (range.start.line, range.start.character) > (range.end.line, range.end.character) {
        return None;
    }

    let start_offset = position_to_byte_offset(text, range.start)?;
    let end_offset = position_to_byte_offset(text, range.end)?;

    (start_offset <= end_offset && end_offset <= text.len()).then_some(start_offset..end_offset)
}

/// Converts an LSP `Position` (line and UTF-16 character offset) to a byte offset within `text`.
pub fn position_to_byte_offset(text: &str, position: Position) -> Option<usize> {
    let target_line = position.line as usize;
    let utf16_offset = position.character as usize;
    let bytes = text.as_bytes();
    let mut current_line = 0;
    let mut utf16_count = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if current_line < target_line {
            if b == b'\n' {
                current_line += 1;
            }
        } else {
            if b == b'\n' || (b == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n') {
                return Some(i);
            }
            if (b & 0xC0) != 0x80 {
                if utf16_count >= utf16_offset {
                    return Some(i);
                }
                utf16_count += if b >= 0xF0 { 2 } else { 1 };
            }
        }
        i += 1;
    }

    (current_line == target_line).then_some(bytes.len())
}

#[cfg(test)]
thread_local! {
    static ON_INDEX_PARSE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_on_index_parse_hook() {
    let hook = ON_INDEX_PARSE_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}

#[cfg(test)]
pub(crate) fn set_on_index_parse_hook(hook: impl FnOnce() + 'static) {
    ON_INDEX_PARSE_HOOK.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    // "あ" is 3 bytes, 1 utf16 code unit
    // "a" is 1 byte, 1 utf16 code unit
    // "😊" is 4 bytes, 2 utf16 code units (surrogate pair)
    // "b" is 1 byte, 1 utf16 code unit
    // Start of line: char 0 -> byte 0
    #[case("あa😊b", 0, 0, Some(0))]
    // End of "あ": char 1 -> byte 3
    #[case("あa😊b", 0, 1, Some(3))]
    // End of "a": char 2 -> byte 4
    #[case("あa😊b", 0, 2, Some(4))]
    // Middle of "😊" (first surrogate): char 3 -> byte 8 (end of emoji)
    // Current implementation returns end of char if offset falls within it.
    #[case("あa😊b", 0, 3, Some(8))]
    // End of "😊": char 4 -> byte 8
    #[case("あa😊b", 0, 4, Some(8))]
    // End of "b": char 5 -> byte 9
    #[case("あa😊b", 0, 5, Some(9))]
    // Beyond line length -> clamped to end of line (byte 9)
    #[case("あa😊b", 0, 6, Some(9))]
    #[case("あa😊b", 0, 100, Some(9))]
    fn test_position_to_byte_offset_utf8_utf16(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            position_to_byte_offset(text, Position::new(line, character)),
            expected
        );
    }

    #[rstest]
    // Normal case (start, middle, end of line 0)
    #[case("line1\nline2", 0, 0, Some(0))]
    #[case("line1\nline2", 0, 2, Some(2))]
    #[case("line1\nline2", 0, 5, Some(5))]
    // Next line (start, middle, end of line 1)
    #[case("line1\nline2", 1, 0, Some(6))]
    #[case("line1\nline2", 1, 2, Some(8))]
    #[case("line1\nline2", 1, 5, Some(11))]
    // Non-existent line
    #[case("line1\nline2", 2, 0, None)]
    // Position beyond line length (should return end of line)
    #[case("line1\nline2", 0, 100, Some(5))]
    #[case("line1\nline2", 1, 100, Some(11))]
    // Empty text
    #[case("", 0, 0, Some(0))]
    #[case("", 0, 1, Some(0))]
    // Single line without newline
    #[case("hello world", 0, 0, Some(0))]
    #[case("hello world", 0, 5, Some(5))]
    #[case("hello world", 0, 11, Some(11))]
    #[case("hello world", 0, 20, Some(11))]
    #[case("hello world", 1, 0, None)]
    fn test_position_to_byte_offset_edge_cases(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            position_to_byte_offset(text, Position::new(line, character)),
            expected
        );
    }

    #[rstest]
    // 1. CRLF basic
    #[case("hello\r\nworld", 0, 0, Some(0))]
    #[case("hello\r\nworld", 0, 5, Some(5))]
    #[case("hello\r\nworld", 0, 6, Some(5))] // clamped
    #[case("hello\r\nworld", 1, 0, Some(7))]
    #[case("hello\r\nworld", 1, 5, Some(12))]
    #[case("hello\r\nworld", 2, 0, None)]
    // 2. CRLF with trailing newline
    #[case("foo\r\nbar\r\n", 0, 3, Some(3))]
    #[case("foo\r\nbar\r\n", 1, 0, Some(5))]
    #[case("foo\r\nbar\r\n", 1, 3, Some(8))]
    #[case("foo\r\nbar\r\n", 2, 0, Some(10))]
    #[case("foo\r\nbar\r\n", 2, 5, Some(10))]
    #[case("foo\r\nbar\r\n", 3, 0, None)]
    // 3. LF with trailing newline
    #[case("foo\nbar\n", 0, 3, Some(3))]
    #[case("foo\nbar\n", 1, 0, Some(4))]
    #[case("foo\nbar\n", 1, 3, Some(7))]
    #[case("foo\nbar\n", 2, 0, Some(8))]
    #[case("foo\nbar\n", 3, 0, None)]
    // 4. Mixed line endings (CRLF and LF)
    #[case("line1\r\nline2\nline3\r\n", 0, 5, Some(5))]
    #[case("line1\r\nline2\nline3\r\n", 1, 0, Some(7))]
    #[case("line1\r\nline2\nline3\r\n", 1, 5, Some(12))]
    #[case("line1\r\nline2\nline3\r\n", 2, 0, Some(13))]
    #[case("line1\r\nline2\nline3\r\n", 2, 5, Some(18))]
    #[case("line1\r\nline2\nline3\r\n", 3, 0, Some(20))]
    #[case("line1\r\nline2\nline3\r\n", 4, 0, None)]
    // 5. Consecutive blank lines (LF)
    #[case("a\n\n\nb", 0, 0, Some(0))]
    #[case("a\n\n\nb", 0, 1, Some(1))]
    #[case("a\n\n\nb", 1, 0, Some(2))]
    #[case("a\n\n\nb", 2, 0, Some(3))]
    #[case("a\n\n\nb", 3, 0, Some(4))]
    #[case("a\n\n\nb", 3, 1, Some(5))]
    #[case("a\n\n\nb", 4, 0, None)]
    // 6. Consecutive blank lines (CRLF)
    #[case("a\r\n\r\n\r\nb", 0, 0, Some(0))]
    #[case("a\r\n\r\n\r\nb", 0, 1, Some(1))]
    #[case("a\r\n\r\n\r\nb", 1, 0, Some(3))]
    #[case("a\r\n\r\n\r\nb", 2, 0, Some(5))]
    #[case("a\r\n\r\n\r\nb", 3, 0, Some(7))]
    #[case("a\r\n\r\n\r\nb", 3, 1, Some(8))]
    #[case("a\r\n\r\n\r\nb", 4, 0, None)]
    // 7. Blank lines only
    #[case("\n\n", 0, 0, Some(0))]
    #[case("\n\n", 1, 0, Some(1))]
    #[case("\n\n", 2, 0, Some(2))]
    #[case("\n\n", 3, 0, None)]
    #[case("\r\n\r\n", 0, 0, Some(0))]
    #[case("\r\n\r\n", 1, 0, Some(2))]
    #[case("\r\n\r\n", 2, 0, Some(4))]
    #[case("\r\n\r\n", 3, 0, None)]
    // 8. Bare CR parity with `str::lines()`
    #[case("abc\r", 0, 10, Some(4))]
    #[case("abc\r", 0, 3, Some(3))]
    #[case("a\rb\nc", 0, 10, Some(3))]
    #[case("a\r\r\n", 0, 10, Some(2))]
    // 9. Mid-surrogate clamping immediately before CRLF
    #[case("🎉\r\n", 0, 1, Some(4))]
    #[case("🎉\r\n", 0, 2, Some(4))]
    fn test_position_to_byte_offset_line_endings(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            position_to_byte_offset(text, Position::new(line, character)),
            expected
        );
    }

    #[rstest]
    // 1. Multi-line CJK text
    // Line 0: "こんにちは" (5 chars, 15 bytes, 5 utf16 units)
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 0, 0, Some(0))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 0, 1, Some(3))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 0, 3, Some(9))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 0, 5, Some(15))]
    // Line 1: "カタカナ" (4 chars, 12 bytes, 4 utf16 units, line_offset = 16)
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 1, 0, Some(16))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 1, 2, Some(22))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 1, 4, Some(28))]
    // Line 2: "漢字と記号：！" (7 chars, 21 bytes, 7 utf16 units, line_offset = 29)
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 2, 0, Some(29))]
    #[case("こんにちは\nカタカナ\n漢字と記号：！", 2, 7, Some(50))]
    // 2. Surrogate pairs SIP/SMP (e.g. '𩸽' U+29E3D, 4B utf-8, 2 utf-16)
    // '魚' (3B, 1 utf16), '𩸽' (4B, 2 utf16), ' ' (1B, 1 utf16), '(' (1B, 1 utf16), 'ホ' (3B, 1 utf16), 'ッ' (3B, 1 utf16), 'ケ' (3B, 1 utf16), ')' (1B, 1 utf16)
    #[case("魚𩸽 (ホッケ)", 0, 0, Some(0))]
    #[case("魚𩸽 (ホッケ)", 0, 1, Some(3))]
    #[case("魚𩸽 (ホッケ)", 0, 2, Some(7))] // mid surrogate snaps to end of char
    #[case("魚𩸽 (ホッケ)", 0, 3, Some(7))]
    #[case("魚𩸽 (ホッケ)", 0, 4, Some(8))]
    #[case("魚𩸽 (ホッケ)", 0, 8, Some(18))]
    #[case("魚𩸽 (ホッケ)", 0, 9, Some(19))]
    // 3. Emojis with skin tone modifiers
    // 👍 (U+1F44D, 4B, 2 utf16) + 🏽 (U+1F3FD, 4B, 2 utf16) = 8 bytes, 4 utf16 units
    #[case("👍🏽", 0, 0, Some(0))]
    #[case("👍🏽", 0, 1, Some(4))]
    #[case("👍🏽", 0, 2, Some(4))]
    #[case("👍🏽", 0, 3, Some(8))]
    #[case("👍🏽", 0, 4, Some(8))]
    // 4. Emoji ZWJ sequences: 👨‍👩‍👧‍👦 (25 bytes, 11 utf16 units)
    #[case("👨‍👩‍👧‍👦", 0, 0, Some(0))]
    #[case("👨‍👩‍👧‍👦", 0, 1, Some(4))]
    #[case("👨‍👩‍👧‍👦", 0, 2, Some(4))]
    #[case("👨‍👩‍👧‍👦", 0, 3, Some(7))]
    #[case("👨‍👩‍👧‍👦", 0, 4, Some(11))]
    #[case("👨‍👩‍👧‍👦", 0, 5, Some(11))]
    #[case("👨‍👩‍👧‍👦", 0, 6, Some(14))]
    #[case("👨‍👩‍👧‍👦", 0, 7, Some(18))]
    #[case("👨‍👩‍👧‍👦", 0, 8, Some(18))]
    #[case("👨‍👩‍👧‍👦", 0, 9, Some(21))]
    #[case("👨‍👩‍👧‍👦", 0, 10, Some(25))]
    #[case("👨‍👩‍👧‍👦", 0, 11, Some(25))]
    #[case("👨‍👩‍👧‍👦", 0, 12, Some(25))]
    // 5. Combining diacritical marks
    // 'e' (1B, 1u), '\u{0301}' (2B, 1u), " and " (5B, 5u), 'か' (3B, 1u), '\u{3099}' (3B, 1u) -> Total: 14B, 9u
    #[case("e\u{0301} and か\u{3099}", 0, 0, Some(0))]
    #[case("e\u{0301} and か\u{3099}", 0, 1, Some(1))]
    #[case("e\u{0301} and か\u{3099}", 0, 2, Some(3))]
    #[case("e\u{0301} and か\u{3099}", 0, 7, Some(8))]
    #[case("e\u{0301} and か\u{3099}", 0, 8, Some(11))]
    #[case("e\u{0301} and か\u{3099}", 0, 9, Some(14))]
    #[case("e\u{0301} and か\u{3099}", 0, 10, Some(14))]
    fn test_position_to_byte_offset_multibyte_advanced(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            position_to_byte_offset(text, Position::new(line, character)),
            expected
        );
    }

    #[rstest]
    // 1. Empty document
    #[case("", 0, 0, Some(0))]
    #[case("", 0, 1, Some(0))]
    #[case("", 0, 100, Some(0))]
    #[case("", 1, 0, None)]
    #[case("", 1, 1, None)]
    // 2. Single char documents
    #[case("x", 0, 0, Some(0))]
    #[case("x", 0, 1, Some(1))]
    #[case("x", 0, 2, Some(1))]
    #[case("x", 1, 0, None)]
    #[case("あ", 0, 0, Some(0))]
    #[case("あ", 0, 1, Some(3))]
    #[case("あ", 0, 2, Some(3))]
    #[case("あ", 1, 0, None)]
    #[case("🎉", 0, 0, Some(0))]
    #[case("🎉", 0, 1, Some(4))]
    #[case("🎉", 0, 2, Some(4))]
    #[case("🎉", 0, 3, Some(4))]
    #[case("🎉", 1, 0, None)]
    // 3. Out-of-bounds line numbers
    #[case("first\nsecond", 10, 0, None)]
    #[case("first\nsecond", u32::MAX, 0, None)]
    #[case("first\nsecond", u32::MAX, u32::MAX, None)]
    // 4. Extreme character offsets (u32::MAX)
    #[case("first\nsecond", 0, u32::MAX, Some(5))]
    #[case("first\nsecond", 1, u32::MAX, Some(12))]
    fn test_position_to_byte_offset_boundaries_and_out_of_bounds(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            position_to_byte_offset(text, Position::new(line, character)),
            expected
        );
    }

    #[test]
    fn test_document_error_display() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let err_not_found = DocumentError::NotFound(uri);
        assert_eq!(
            err_not_found.to_string(),
            "document not found: file:///test.zsh"
        );

        let range = Range::new(Position::new(0, 5), Position::new(0, 2));
        let err_range = DocumentError::InvalidRange(range);
        assert!(err_range.to_string().contains("invalid range"));

        let err_outdated = DocumentError::OutdatedVersion {
            current: 3,
            received: 2,
        };
        assert_eq!(
            err_outdated.to_string(),
            "outdated version received: current 3, received 2"
        );
    }

    #[test]
    fn test_document_state_new_and_getters() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let state = DocumentState::new(uri.clone(), 1, "hello world".to_string());
        assert_eq!(state.uri(), &uri);
        assert_eq!(state.version(), 1);
        assert_eq!(state.text(), "hello world");
    }

    #[test]
    fn test_document_state_apply_full_sync() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 1, "initial".to_string());

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "full replacement".to_string(),
        }];

        let result = state.apply_changes(2, changes);
        assert!(result.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "full replacement");
    }

    #[test]
    fn test_document_state_apply_incremental_sync() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 1, "line1\nline2\nline3".to_string());

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(1, 0), Position::new(1, 5))),
            range_length: None,
            text: "new line 2".to_string(),
        }];

        let result = state.apply_changes(2, changes);
        assert!(result.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "line1\nnew line 2\nline3");
    }

    #[test]
    fn test_document_state_apply_multiple_incremental_changes() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 1, "foo bar baz".to_string());

        let changes = vec![
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 0), Position::new(0, 3))),
                range_length: None,
                text: "FOO".to_string(),
            },
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 8), Position::new(0, 11))),
                range_length: None,
                text: "BAZ".to_string(),
            },
        ];

        let result = state.apply_changes(2, changes);
        assert!(result.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "FOO bar BAZ");
    }

    #[test]
    fn test_document_state_atomic_rollback_on_invalid_range() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 1, "stable text".to_string());

        let changes = vec![
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 0), Position::new(0, 6))),
                range_length: None,
                text: "modified".to_string(),
            },
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(50, 0), Position::new(50, 5))),
                range_length: None,
                text: "fail".to_string(),
            },
        ];

        let result = state.apply_changes(2, changes);
        assert!(result.is_err());
        assert_eq!(state.version(), 1);
        assert_eq!(state.text(), "stable text");
    }

    #[test]
    fn test_document_state_outdated_version_rejected() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 5, "current content".to_string());

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "stale content".to_string(),
        }];

        let result = state.apply_changes(4, changes);
        assert_eq!(
            result,
            Err(DocumentError::OutdatedVersion {
                current: 5,
                received: 4
            })
        );
        assert_eq!(state.version(), 5);
        assert_eq!(state.text(), "current content");
    }

    #[test]
    fn test_document_state_same_version_allowed() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 2, "content v2".to_string());

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "content v2 updated".to_string(),
        }];

        let result = state.apply_changes(2, changes);
        assert!(result.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "content v2 updated");
    }

    #[test]
    fn test_document_state_get_line_prefix() {
        let uri = Url::parse("file:///test.zsh").unwrap();
        let state = DocumentState::new(
            uri.clone(),
            1,
            "first line\ngit status --short\n日本語のテスト".to_string(),
        );

        // Line 0
        assert_eq!(
            state.get_line_prefix(Position::new(0, 5)),
            Some("first".to_string())
        );

        // Line 1 middle
        assert_eq!(
            state.get_line_prefix(Position::new(1, 6)),
            Some("git st".to_string())
        );

        // Line 1 start
        assert_eq!(
            state.get_line_prefix(Position::new(1, 0)),
            Some("".to_string())
        );

        // Line 2 multibyte ("日本語" = 3 UTF-16 units)
        assert_eq!(
            state.get_line_prefix(Position::new(2, 3)),
            Some("日本語".to_string())
        );

        // Line 10 out of bounds
        assert_eq!(state.get_line_prefix(Position::new(10, 0)), None);
    }

    #[rstest]
    #[case("git commit \\\n  --am", 1, 6, Some("git commit   --am"))]
    #[case(
        "git \\\r\n  commit \\\r\n  --amend",
        2,
        9,
        Some("git   commit   --amend")
    )]
    #[case("echo hello \\\\\ngit st", 1, 6, Some("git st"))]
    #[case("# comment \\\ngit st", 1, 6, Some("git st"))]
    #[case("echo hi # inline comment \\\ngit st", 1, 6, Some("git st"))]
    #[case("echo 'literal \\\ngit st", 1, 6, Some("git st"))]
    #[case("echo \"foo \\\nbar", 1, 3, Some("echo \"foo bar"))]
    #[case("echo ${#var} \\\nnext", 1, 4, Some("echo ${#var} next"))]
    #[case("echo a#b \\\nnext", 1, 4, Some("echo a#b next"))]
    #[case("echo a \\\\\\\nnext", 1, 4, Some("echo a \\\\next"))]
    #[case("echo \\${ # comment \\\nnext", 1, 4, Some("next"))]
    #[case("echo \\\\${#var} \\\nnext", 1, 4, Some("echo \\\\${#var} next"))]
    #[case("echo a\\;# comment \\\nnext", 1, 4, Some("echo a\\;# comment next"))]
    #[case("echo a\\ # comment \\\nnext", 1, 4, Some("echo a\\ # comment next"))]
    #[case(
        "echo `echo hi`# comment \\\nnext",
        1,
        4,
        Some("echo `echo hi`# comment next")
    )]
    #[case("echo }# comment \\\nnext", 1, 4, Some("echo }# comment next"))]
    #[case(
        "echo `echo hi # comment \\\nnext",
        1,
        4,
        Some("echo `echo hi # comment next")
    )]
    #[case("echo `echo hi # comment \\\\\nnext", 1, 4, Some("next"))]
    #[case(
        "echo \"`echo hi # comment \\\nnext",
        1,
        4,
        Some("echo \"`echo hi # comment next")
    )]
    #[case("echo \"`echo hi # comment \\\\\nnext", 1, 4, Some("next"))]
    #[case("echo $'a\\'' \\\nnext", 1, 4, Some("echo $'a\\'' next"))]
    #[case("echo $'unclosed \\\nnext", 1, 4, Some("next"))]
    #[case(
        "echo ${x:-{a} #still \\\nnext",
        1,
        4,
        Some("echo ${x:-{a} #still next")
    )]
    #[case("echo ${x:-{a}} # comment \\\nnext", 1, 4, Some("next"))]
    #[case(
        "echo \"$(echo \" # \")\" \\\nnext",
        1,
        4,
        Some("echo \"$(echo \" # \")\" next")
    )]
    #[case("echo $( (echo a)# comment \\\nnext", 1, 4, Some("next"))]
    #[case("echo hi \\\r\r\nnext", 1, 4, Some("next"))]
    fn test_document_state_get_line_prefix_backslash_continuation(
        #[case] text: &str,
        #[case] line: u32,
        #[case] character: u32,
        #[case] expected: Option<&str>,
    ) {
        let uri = Url::parse("file:///multiline.zsh").unwrap();
        let state = DocumentState::new(uri, 1, text.to_string());
        assert_eq!(
            state.get_line_prefix(Position::new(line, character)),
            expected.map(str::to_string)
        );
    }

    #[test]
    fn test_document_manager_crud_lifecycle() {
        let manager = DocumentManager::new();
        assert!(manager.is_empty());
        assert_eq!(manager.len(), 0);

        let uri1 = Url::parse("file:///doc1.zsh").unwrap();
        let uri2 = Url::parse("file:///doc2.zsh").unwrap();

        // 1. Open doc1
        manager.open(uri1.clone(), 1, "doc1 content".to_string());
        assert!(!manager.is_empty());
        assert_eq!(manager.len(), 1);
        assert!(manager.contains(&uri1));
        assert_eq!(manager.get_content(&uri1), Some("doc1 content".to_string()));

        // 2. Open doc2
        manager.open(uri2.clone(), 1, "doc2 content".to_string());
        assert_eq!(manager.len(), 2);
        assert!(manager.contains(&uri2));

        // 3. Apply changes to doc1
        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "doc1 updated".to_string(),
        }];
        let res = manager.apply_changes(&uri1, 2, changes);
        assert!(res.is_ok());
        assert_eq!(manager.get_content(&uri1), Some("doc1 updated".to_string()));
        assert_eq!(manager.get_content(&uri2), Some("doc2 content".to_string()));

        // 4. Line prefix
        assert_eq!(
            manager.get_line_prefix(&uri1, Position::new(0, 4)),
            Some("doc1".to_string())
        );

        // 5. Close doc1
        let closed = manager.close(&uri1);
        assert!(closed.is_some());
        assert_eq!(closed.unwrap().text(), "doc1 updated");
        assert!(!manager.contains(&uri1));
        assert_eq!(manager.get_content(&uri1), None);
        assert_eq!(manager.len(), 1);

        // 6. Close non-existent
        assert!(manager.close(&uri1).is_none());

        // 7. Close doc2
        assert!(manager.close(&uri2).is_some());
        assert!(manager.is_empty());
        assert_eq!(manager.len(), 0);
    }

    #[test]
    fn test_document_manager_apply_changes_not_found() {
        let manager = DocumentManager::new();
        let uri = Url::parse("file:///not_found.zsh").unwrap();

        let res = manager.apply_changes(&uri, 1, vec![]);
        assert_eq!(res, Err(DocumentError::NotFound(uri)));
    }

    #[test]
    fn test_document_manager_get_line_prefix_not_found() {
        let manager = DocumentManager::new();
        let uri = Url::parse("file:///not_found.zsh").unwrap();

        assert_eq!(manager.get_line_prefix(&uri, Position::new(0, 0)), None);
    }

    #[test]
    fn test_document_state_extreme_versions() {
        let uri = Url::parse("file:///extreme.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), i32::MIN, "start".to_string());
        assert_eq!(state.version(), i32::MIN);

        // Update to 0
        let res = state.apply_changes(0, vec![]);
        assert!(res.is_ok());
        assert_eq!(state.version(), 0);

        // Update to i32::MAX
        let res2 = state.apply_changes(i32::MAX, vec![]);
        assert!(res2.is_ok());
        assert_eq!(state.version(), i32::MAX);

        // Outdated attempt
        let res3 = state.apply_changes(i32::MAX - 1, vec![]);
        assert_eq!(
            res3,
            Err(DocumentError::OutdatedVersion {
                current: i32::MAX,
                received: i32::MAX - 1
            })
        );
    }

    #[test]
    fn test_document_manager_get_and_get_mut() {
        let manager = DocumentManager::new();
        let uri = Url::parse("file:///doc.zsh").unwrap();
        manager.open(uri.clone(), 1, "initial".to_string());

        {
            let doc_ref = manager.get(&uri).unwrap();
            assert_eq!(doc_ref.text(), "initial");
        }

        {
            let mut doc_mut = manager.get_mut(&uri).unwrap();
            doc_mut
                .apply_changes(
                    2,
                    vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: "modified directly".to_string(),
                    }],
                )
                .unwrap();
        }

        assert_eq!(
            manager.get_content(&uri),
            Some("modified directly".to_string())
        );
    }

    #[tokio::test]
    async fn test_document_manager_concurrent_operations() {
        let manager = Arc::new(DocumentManager::new());
        let mut handles = Vec::new();

        for i in 0..20 {
            let mgr = Arc::clone(&manager);
            handles.push(tokio::spawn(async move {
                let uri = Url::parse(&format!("file:///concurrent_{i}.zsh")).unwrap();
                // Open
                mgr.open(uri.clone(), 1, format!("initial_{i}"));
                assert!(mgr.contains(&uri));

                // Apply changes
                for ver in 2..=10 {
                    let change = TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: format!("version_{ver}_{i}"),
                    };
                    mgr.apply_changes(&uri, ver, vec![change]).unwrap();
                }

                // Verify
                assert_eq!(mgr.get_content(&uri), Some(format!("version_10_{i}")));

                // Close
                let closed = mgr.close(&uri);
                assert!(closed.is_some());
                assert_eq!(closed.unwrap().text(), format!("version_10_{i}"));
                assert!(!mgr.contains(&uri));
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        assert!(manager.is_empty());
    }

    #[test]
    fn test_document_state_empty_changes() {
        let uri = Url::parse("file:///empty_changes.zsh").unwrap();
        let mut state = DocumentState::new(uri.clone(), 1, "original".to_string());

        // Apply empty change list with bumped version
        let res = state.apply_changes(2, vec![]);
        assert!(res.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "original");
    }

    #[tokio::test]
    async fn test_document_manager_same_uri_concurrent_operations() {
        let manager = Arc::new(DocumentManager::new());
        let shared_uri = Url::parse("file:///shared_doc.zsh").unwrap();
        let mut handles = Vec::new();

        for i in 0..20 {
            let mgr = Arc::clone(&manager);
            let uri = shared_uri.clone();
            handles.push(tokio::spawn(async move {
                for iter in 0..50 {
                    let version = i * 100 + iter + 1;
                    // Mix of operations
                    match iter % 5 {
                        0 => {
                            mgr.open(
                                uri.clone(),
                                version,
                                format!("opened by task {i} iter {iter}"),
                            );
                        }
                        1 => {
                            let _ = mgr.apply_changes(
                                &uri,
                                version,
                                vec![TextDocumentContentChangeEvent {
                                    range: None,
                                    range_length: None,
                                    text: format!("edited by task {i} iter {iter}"),
                                }],
                            );
                        }
                        2 => {
                            let _ = mgr.get_content(&uri);
                        }
                        3 => {
                            let _ = mgr.get_line_prefix(&uri, Position::new(0, 5));
                        }
                        4 => {
                            let _ = mgr.close(&uri);
                        }
                        _ => unreachable!(),
                    }
                }
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[test]
    fn test_document_state_cascading_batch_changes() {
        let uri = Url::parse("file:///cascade.zsh").unwrap();
        let mut state = DocumentState::new(uri, 1, "first line".to_string());

        // Batch of 3 changes executed sequentially
        let changes = vec![
            // 1. Append two new lines
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 10), Position::new(0, 10))),
                range_length: None,
                text: "\nsecond line\nthird line".to_string(),
            },
            // 2. Modify newly created line 1: "second line" -> "2nd line"
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(1, 0), Position::new(1, 11))),
                range_length: None,
                text: "2nd line".to_string(),
            },
            // 3. Append null byte + suffix to line 2
            TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(2, 10), Position::new(2, 10))),
                range_length: None,
                text: "\0_suffix".to_string(),
            },
        ];

        let res = state.apply_changes(2, changes);
        assert!(res.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "first line\n2nd line\nthird line\0_suffix");
    }

    #[test]
    fn test_document_state_empty_doc_incremental_insert() {
        let uri = Url::parse("file:///empty_insert.zsh").unwrap();
        let mut state = DocumentState::new(uri, 1, "".to_string());

        let changes = vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(0, 0), Position::new(0, 0))),
            range_length: None,
            text: "inserted text\nsecond".to_string(),
        }];

        let res = state.apply_changes(2, changes);
        assert!(res.is_ok());
        assert_eq!(state.version(), 2);
        assert_eq!(state.text(), "inserted text\nsecond");
    }

    #[test]
    fn test_document_state_index_cache_hit_and_clone_sharing() {
        let uri = Url::parse("file:///cache_hit.zsh").unwrap();
        let state = DocumentState::new(uri, 1, "my_fn() { local x=1; }\n".to_string());

        let idx1 = state.index();
        let idx2 = state.index();
        assert!(Arc::ptr_eq(&idx1, &idx2));
        assert_eq!(idx1.functions.len(), 1);
        assert_eq!(idx1.functions[0].name, "my_fn");

        let cloned = state.clone();
        let idx3 = cloned.index();
        assert!(Arc::ptr_eq(&idx1, &idx3));
    }

    #[test]
    fn test_document_state_index_cache_invalidated_on_apply_changes() {
        let uri = Url::parse("file:///cache_invalidate.zsh").unwrap();
        let mut state = DocumentState::new(uri, 1, "FOO=1\n".to_string());

        let idx1 = state.index();
        assert_eq!(idx1.variables.len(), 1);
        assert_eq!(idx1.variables[0].name, "FOO");

        let changes = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "FOO=1\nBAR=2\n".to_string(),
        }];
        state.apply_changes(2, changes).unwrap();

        let idx2 = state.index();
        assert!(!Arc::ptr_eq(&idx1, &idx2));
        assert_eq!(idx2.variables.len(), 2);
        assert_eq!(idx2.variables[1].name, "BAR");
    }

    #[test]
    fn test_document_state_index_cache_preserved_on_failed_apply_changes() {
        let uri = Url::parse("file:///cache_rollback.zsh").unwrap();
        let mut state = DocumentState::new(uri, 2, "FOO=1\n".to_string());

        let idx1 = state.index();

        // Outdated version should fail and preserve existing cache
        let outdated = vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "BAR=2\n".to_string(),
        }];
        assert!(matches!(
            state.apply_changes(1, outdated),
            Err(DocumentError::OutdatedVersion { .. })
        ));
        assert!(Arc::ptr_eq(&idx1, &state.index()));

        // Invalid range should fail and preserve existing cache
        let invalid_range = vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(99, 0), Position::new(99, 1))),
            range_length: None,
            text: "x".to_string(),
        }];
        assert!(matches!(
            state.apply_changes(3, invalid_range),
            Err(DocumentError::InvalidRange(_))
        ));
        assert!(Arc::ptr_eq(&idx1, &state.index()));
    }

    #[test]
    fn test_get_index_releases_dashmap_lock_before_parsing() {
        let mgr = DocumentManager::new();
        let uri = Url::parse("file:///lock_scope.zsh").unwrap();
        mgr.open(uri.clone(), 1, "FOO=1\n".to_string());

        let mgr_clone = mgr.clone();
        let uri_clone = uri.clone();
        set_on_index_parse_hook(move || {
            let (tx, rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let acquired = mgr_clone.get_mut(&uri_clone).is_some();
                let _ = tx.send(acquired);
            });
            let acquired = rx
                .recv_timeout(std::time::Duration::from_millis(200))
                .expect("DashMap shard write lock should not be blocked during cold index parse");
            assert!(acquired);
            handle.join().unwrap();
        });

        let idx1 = mgr.get_index(&uri).unwrap();
        let idx2 = mgr.get_index(&uri).unwrap();
        assert!(Arc::ptr_eq(&idx1, &idx2));
        assert_eq!(idx1.variables[0].name, "FOO");
    }

    #[test]
    fn test_document_state_apply_changes_reversed_range_and_split_surrogate() {
        let uri = Url::parse("file:///edge_ranges.zsh").unwrap();

        // 1. Reversed range on same line (start > end)
        let mut state_same = DocumentState::new(uri.clone(), 1, "abcdef".to_string());
        let err_same = state_same
            .apply_changes(
                2,
                vec![TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(0, 4), Position::new(0, 2))),
                    range_length: None,
                    text: "x".to_string(),
                }],
            )
            .unwrap_err();
        assert!(matches!(err_same, DocumentError::InvalidRange(_)));
        assert_eq!(state_same.text(), "abcdef");

        // 2. Reversed range across lines (start.line > end.line)
        let mut state_multi = DocumentState::new(uri.clone(), 1, "line1\nline2".to_string());
        let err_multi = state_multi
            .apply_changes(
                2,
                vec![TextDocumentContentChangeEvent {
                    range: Some(Range::new(Position::new(1, 0), Position::new(0, 2))),
                    range_length: None,
                    text: "x".to_string(),
                }],
            )
            .unwrap_err();
        assert!(matches!(err_multi, DocumentError::InvalidRange(_)));
        assert_eq!(state_multi.text(), "line1\nline2");

        // 3. Split surrogate pair UTF-16 offset (🎉 is 2 UTF-16 code units; col 1 is mid-surrogate)
        let mut state_surrogate = DocumentState::new(uri, 1, "🎉abc".to_string());
        let res = state_surrogate.apply_changes(
            2,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 1), Position::new(0, 1))),
                range_length: None,
                text: "X".to_string(),
            }],
        );
        // Should not panic and must produce valid UTF-8
        assert!(res.is_ok() || matches!(res, Err(DocumentError::InvalidRange(_))));
        assert!(std::str::from_utf8(state_surrogate.text().as_bytes()).is_ok());
    }

    #[test]
    fn test_document_state_apply_changes_rejects_clamped_inverted_ranges() {
        let uri = Url::parse("file:///clamped_inverted.zsh").unwrap();

        let cases = [
            // Past-EOL clamping on a single line (both endpoints clamp to byte offset 2)
            ("ab", Range::new(Position::new(0, 10), Position::new(0, 5))),
            ("ab", Range::new(Position::new(0, 3), Position::new(0, 2))),
            // Empty document (both endpoints clamp to byte offset 0)
            ("", Range::new(Position::new(0, 1), Position::new(0, 0))),
            // Mid-surrogate clamping ("🎉" is 2 UTF-16 units; cols 1 and 2 both map to byte 4)
            (
                "🎉abc",
                Range::new(Position::new(0, 2), Position::new(0, 1)),
            ),
            // Mid-surrogate clamping ("😊" spans cols 2..4; cols 3 and 4 both map to byte 8)
            (
                "あa😊b",
                Range::new(Position::new(0, 4), Position::new(0, 3)),
            ),
            // CRLF past-EOL clamping (both endpoints clamp to line end byte offset 2)
            (
                "ab\r\ncd",
                Range::new(Position::new(0, 10), Position::new(0, 3)),
            ),
        ];

        for (initial, range) in cases {
            let mut state = DocumentState::new(uri.clone(), 1, initial.to_string());
            let err = state
                .apply_changes(
                    2,
                    vec![TextDocumentContentChangeEvent {
                        range: Some(range),
                        range_length: None,
                        text: "X".to_string(),
                    }],
                )
                .unwrap_err();
            assert_eq!(err, DocumentError::InvalidRange(range));
            assert_eq!(state.text(), initial);
            assert_eq!(state.version(), 1);
        }

        // Atomic rollback on batch changes: valid edit followed by clamped inverted range
        let mut state = DocumentState::new(uri, 1, "FOO=1\n".to_string());
        let idx1 = state.index();
        let inverted_range = Range::new(Position::new(0, 10), Position::new(0, 5));
        let err = state
            .apply_changes(
                2,
                vec![
                    TextDocumentContentChangeEvent {
                        range: Some(Range::new(Position::new(0, 0), Position::new(0, 3))),
                        range_length: None,
                        text: "BAR".to_string(),
                    },
                    TextDocumentContentChangeEvent {
                        range: Some(inverted_range),
                        range_length: None,
                        text: "X".to_string(),
                    },
                ],
            )
            .unwrap_err();
        assert_eq!(err, DocumentError::InvalidRange(inverted_range));
        assert_eq!(state.text(), "FOO=1\n");
        assert_eq!(state.version(), 1);
        assert!(Arc::ptr_eq(&idx1, &state.index()));
    }

    #[test]
    fn test_document_state_apply_changes_allows_clamped_non_inverted_ranges() {
        let uri = Url::parse("file:///clamped_valid.zsh").unwrap();

        let cases = [
            (
                "ab",
                Range::new(Position::new(0, 5), Position::new(0, 10)),
                "X",
                "abX",
            ),
            (
                "ab",
                Range::new(Position::new(0, 10), Position::new(0, 10)),
                "!",
                "ab!",
            ),
            (
                "🎉abc",
                Range::new(Position::new(0, 1), Position::new(0, 2)),
                "X",
                "🎉Xabc",
            ),
        ];

        for (initial, range, replacement, expected) in cases {
            let mut state = DocumentState::new(uri.clone(), 1, initial.to_string());
            let res = state.apply_changes(
                2,
                vec![TextDocumentContentChangeEvent {
                    range: Some(range),
                    range_length: None,
                    text: replacement.to_string(),
                }],
            );
            assert!(res.is_ok());
            assert_eq!(state.version(), 2);
            assert_eq!(state.text(), expected);
            assert!(std::str::from_utf8(state.text().as_bytes()).is_ok());
        }
    }

    #[test]
    fn test_resolve_change_byte_range() {
        // Valid same-line and cross-line ranges
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(0, 1), Position::new(0, 4))
            ),
            Some(1..4)
        );
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(0, 3), Position::new(1, 2))
            ),
            Some(3..8)
        );

        // Inverted same-line (in-bounds, past-EOL clamped, mid-surrogate clamped)
        assert_eq!(
            resolve_change_byte_range(
                "abcdef",
                Range::new(Position::new(0, 4), Position::new(0, 2))
            ),
            None
        );
        assert_eq!(
            resolve_change_byte_range("ab", Range::new(Position::new(0, 10), Position::new(0, 5))),
            None
        );
        assert_eq!(
            resolve_change_byte_range(
                "🎉abc",
                Range::new(Position::new(0, 2), Position::new(0, 1))
            ),
            None
        );

        // Inverted cross-line (in-bounds and out-of-bounds start.line)
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(1, 0), Position::new(0, 2))
            ),
            None
        );
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(5, 0), Position::new(0, 0))
            ),
            None
        );

        // Non-inverted with out-of-bounds start.line or end.line
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(5, 0), Position::new(5, 1))
            ),
            None
        );
        assert_eq!(
            resolve_change_byte_range(
                "line1\nline2",
                Range::new(Position::new(0, 0), Position::new(5, 0))
            ),
            None
        );

        // CRLF past-EOL non-inverted vs inverted
        assert_eq!(
            resolve_change_byte_range(
                "ab\r\ncd",
                Range::new(Position::new(0, 5), Position::new(0, 10))
            ),
            Some(2..2)
        );
        assert_eq!(
            resolve_change_byte_range(
                "ab\r\ncd",
                Range::new(Position::new(0, 10), Position::new(0, 5))
            ),
            None
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::kani_utils::{any_position, any_range, with_any_utf8};

    #[kani::proof]
    #[kani::unwind(8)]
    fn kani_fast_resolve_change_byte_range_safety_and_invariants() {
        with_any_utf8::<6>(|text| {
            let range = any_range();
            let is_inverted =
                (range.start.line, range.start.character) > (range.end.line, range.end.character);

            let mut newline_count: u32 = 0;
            let bytes = text.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    newline_count += 1;
                }
                i += 1;
            }

            match resolve_change_byte_range(text, range) {
                Some(byte_range) => {
                    // 1. Regression invariant: inverted LSP ranges must never resolve to Some.
                    assert!(!is_inverted);
                    assert!(range.end.line <= newline_count);

                    // 2. Slice & UTF-8 boundary safety for `String::replace_range`.
                    assert!(byte_range.start <= byte_range.end);
                    assert!(byte_range.end <= text.len());
                    assert!(text.is_char_boundary(byte_range.start));
                    assert!(text.is_char_boundary(byte_range.end));

                    // 3. CRLF integrity: neither endpoint may split a `\r\n` line terminator.
                    let splits_crlf = |idx: usize| {
                        idx > 0
                            && idx < bytes.len()
                            && bytes[idx - 1] == b'\r'
                            && bytes[idx] == b'\n'
                    };
                    assert!(!splits_crlf(byte_range.start));
                    assert!(!splits_crlf(byte_range.end));
                }
                None => {
                    // 4. Completeness: valid non-inverted in-bounds ranges are never falsely rejected.
                    assert!(is_inverted || range.end.line > newline_count);
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn kani_deep_position_to_byte_offset_multiline_monotonicity() {
        with_any_utf8::<10>(|text| {
            let bytes = text.as_bytes();
            let mut newline_count: u32 = 0;
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    newline_count += 1;
                }
                i += 1;
            }

            assert_eq!(position_to_byte_offset(text, Position::new(0, 0)), Some(0));

            let check_offset = |pos: Position, res: Option<usize>| match res {
                Some(off) => {
                    assert!(pos.line <= newline_count);
                    assert!(off <= text.len());
                    assert!(text.is_char_boundary(off));
                    assert!(
                        !(off > 0
                            && off < bytes.len()
                            && bytes[off - 1] == b'\r'
                            && bytes[off] == b'\n')
                    );
                    let mut line_at_off: u32 = 0;
                    let mut k = 0;
                    while k < off {
                        if bytes[k] == b'\n' {
                            line_at_off += 1;
                        }
                        k += 1;
                    }
                    assert_eq!(line_at_off, pos.line);
                }
                None => {
                    assert!(pos.line > newline_count);
                }
            };

            let p1 = any_position();
            let p2 = any_position();
            let r1 = position_to_byte_offset(text, p1);
            let r2 = position_to_byte_offset(text, p2);
            check_offset(p1, r1);
            check_offset(p2, r2);

            if (p1.line, p1.character) <= (p2.line, p2.character)
                && let (Some(o1), Some(o2)) = (r1, r2)
            {
                assert!(o1 <= o2);
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn kani_fast_get_line_prefix_step_safety_and_invariants() {
        with_any_utf8::<5>(|text| {
            let bytes = text.as_bytes();
            let mut newline_count: u32 = 0;
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    newline_count += 1;
                }
                i += 1;
            }

            let pos = any_position();
            match line_prefix_current_segment(text, pos) {
                Some((line_start, seg)) => {
                    assert!(pos.line <= newline_count);
                    assert!(line_start <= text.len());
                    assert!(text.is_char_boundary(line_start));
                    assert!(line_start + seg.len() <= text.len());
                    assert!(text.is_char_boundary(line_start + seg.len()));
                    let seg_bytes = seg.as_bytes();
                    let mut j = 0;
                    while j < seg_bytes.len() {
                        assert_ne!(seg_bytes[j], b'\n');
                        j += 1;
                    }
                    if pos == Position::new(0, 0) {
                        assert!(seg.is_empty());
                    }
                    if pos.line == 0 {
                        assert_eq!(line_start, 0);
                        assert_eq!(prev_continued_line_segment(text, line_start), None);
                    } else {
                        assert!(line_start > 0 && bytes[line_start - 1] == b'\n');
                        let prev = prev_continued_line_segment(text, line_start);
                        if let Some((prev_start, prev_seg)) = prev {
                            assert!(prev_start < line_start);
                            assert!(text.is_char_boundary(prev_start));
                            assert!(prev_start + prev_seg.len() < line_start);
                            assert!(text.is_char_boundary(prev_start + prev_seg.len()));
                            let pbytes = prev_seg.as_bytes();
                            let mut k = 0;
                            while k < pbytes.len() {
                                assert_ne!(pbytes[k], b'\n');
                                k += 1;
                            }
                        }
                        if (text == "a\\\nb" || text == "a\\\r\nb") && pos.line == 1 {
                            assert_eq!(prev, Some((0, "a")));
                        }
                        if text == "#\\\nb" && pos.line == 1 {
                            assert_eq!(prev, None);
                        }
                    }
                }
                None => {
                    assert!(pos.line > newline_count);
                }
            }
        });
    }

    #[kani::proof]
    #[kani::unwind(9)]
    fn kani_deep_get_line_prefix_multiline_shell_symbols() {
        const ALPHABET: [u8; 8] = [b'a', b'\\', b'\n', b'\r', b'#', b'\'', b'"', b' '];
        let mut buf = [0u8; 7];
        let mut idx = 0;
        while idx < buf.len() {
            buf[idx] = ALPHABET[(kani::any::<u8>() & 0x07) as usize];
            idx += 1;
        }
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        // SAFETY: `ALPHABET` contains only ASCII bytes.
        let text = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
        let bytes = text.as_bytes();
        let mut newline_count: u32 = 0;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\n' {
                newline_count += 1;
            }
            i += 1;
        }

        let pos = any_position();
        match line_prefix_current_segment(text, pos) {
            Some((line_start, seg)) => {
                assert!(pos.line <= newline_count);
                assert!(line_start <= len);
                assert!(line_start + seg.len() <= len);
                if pos == Position::new(0, 0) {
                    assert!(seg.is_empty());
                }
                if pos.line > 0 {
                    let step1 = prev_continued_line_segment(text, line_start);
                    let step2 = if let Some((p1_start, p1_seg)) = step1 {
                        assert!(p1_start < line_start);
                        assert!(p1_start + p1_seg.len() < line_start);
                        let p1_bytes = p1_seg.as_bytes();
                        let mut k = 0;
                        while k < p1_bytes.len() {
                            assert_ne!(p1_bytes[k], b'\n');
                            k += 1;
                        }
                        let s2 = prev_continued_line_segment(text, p1_start);
                        if let Some((p2_start, p2_seg)) = s2 {
                            assert!(p2_start < p1_start);
                            assert!(p2_start + p2_seg.len() < p1_start);
                            let p2_bytes = p2_seg.as_bytes();
                            let mut m = 0;
                            while m < p2_bytes.len() {
                                assert_ne!(p2_bytes[m], b'\n');
                                m += 1;
                            }
                        }
                        s2
                    } else {
                        None
                    };

                    if text == "a\\\na\\\na" && pos.line == 2 {
                        assert_eq!(step1, Some((3, "a")));
                        assert_eq!(step2, Some((0, "a")));
                    }
                    if text == "a\\\r\na" && pos.line == 1 {
                        assert_eq!(step1, Some((0, "a")));
                    }
                    if text == "#\\\na\\\na" && pos.line == 2 {
                        assert_eq!(step1, Some((3, "a")));
                        assert_eq!(step2, None);
                    }
                }
            }
            None => {
                assert!(pos.line > newline_count);
            }
        }
    }
}
