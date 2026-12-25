//! How much there is to read on a page.

/// Characters in a page's body, leaving out spaces.
#[derive(Debug, Default, PartialEq)]
pub(super) struct TextLength {
    pub(super) all: usize,
    /// Outside links and buttons.
    pub(super) prose: usize,
}

pub(super) fn text_length(html: &[u8]) -> TextLength {
    let mut rest = &html[find(html, b"<body").unwrap_or(0)..];
    let mut length = TextLength::default();
    let mut in_link = false;
    while !rest.is_empty() {
        let text = rest.iter().position(|b| *b == b'<').unwrap_or(rest.len());
        // Count characters, not the extra bytes that non-Latin scripts take in UTF-8.
        let visible = |b: &&u8| !b.is_ascii_whitespace() && (**b & 0xc0) != 0x80;
        let seen = rest[..text].iter().filter(visible).count();
        length.all += seen;
        length.prose += if in_link { 0 } else { seen };
        rest = &rest[text..];
        let end = rest.iter().position(|b| *b == b'>');
        let tag = &rest[..end.unwrap_or(rest.len())];
        let name = tag
            .split(|b| b.is_ascii_whitespace())
            .next()
            .unwrap_or_default();
        match name.to_ascii_lowercase().as_slice() {
            b"<a" | b"<button" => in_link = true,
            b"</a" | b"</button" => in_link = false,
            _ => {}
        }
        rest = end.map_or(&[], |end| &rest[end + 1..]);
    }
    length
}

pub(super) fn find(html: &[u8], tag: &[u8]) -> Option<usize> {
    html.windows(tag.len())
        .position(|w| w.eq_ignore_ascii_case(tag))
}
