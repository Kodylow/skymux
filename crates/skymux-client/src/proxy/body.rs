//! Where the body of a plain `http://` request ends.

/// How much of the app's data still belongs to the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rest {
    Length(u64),
    Chunked(Chunk),
}

/// The part of a chunked body that comes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Chunk {
    /// The line with the next chunk's length, `None` before its first digit.
    Size(Option<u64>),
    /// What may follow that length on its line.
    Extension(u64),
    Data(u64),
    /// The end of the line after a chunk's data.
    End,
    /// Lines after the last chunk. An empty one ends the body.
    Trailer {
        is_empty: bool,
    },
}

const NOTHING: Rest = Rest::Length(0);

impl Rest {
    pub(super) const CHUNKED: Self = Self::Chunked(Chunk::Size(None));

    /// How many of `data` belong to the request. The rest of it comes after.
    pub(super) fn take(&mut self, data: &[u8]) -> usize {
        let mut taken = 0;
        while taken < data.len() && *self != NOTHING {
            let left = &data[taken..];
            match self {
                Self::Length(more) | Self::Chunked(Chunk::Data(more)) => {
                    let n = (*more).min(left.len() as u64);
                    *more -= n;
                    taken += n as usize;
                    if *self == Self::Chunked(Chunk::Data(0)) {
                        *self = Self::Chunked(Chunk::End);
                    }
                }
                Self::Chunked(chunk) => {
                    let Some(next) = chunk.after(left[0]) else {
                        // The server can't make sense of it either.
                        *self = NOTHING;
                        return taken;
                    };
                    taken += 1;
                    *self = next;
                }
            }
        }
        taken
    }
}

impl Chunk {
    /// What follows `byte`, or `None` if a chunked body has no such byte here.
    fn after(self, byte: u8) -> Option<Rest> {
        let next = match (self, byte) {
            (Self::Size(size), digit) if digit.is_ascii_hexdigit() => {
                let digit = (digit as char).to_digit(16)?;
                let size = size.unwrap_or(0).checked_mul(16)?;
                Self::Size(Some(size + u64::from(digit)))
            }
            (Self::Size(Some(0)) | Self::Extension(0), b'\n') => Self::Trailer { is_empty: true },
            (Self::Size(Some(size)) | Self::Extension(size), b'\n') => Self::Data(size),
            (Self::Size(Some(size)), b'\r' | b';' | b' ' | b'\t') | (Self::Extension(size), _) => {
                Self::Extension(size)
            }
            (Self::End, b'\r') => Self::End,
            (Self::End, b'\n') => Self::Size(None),
            (Self::Trailer { is_empty: true }, b'\n') => return Some(NOTHING),
            (Self::Trailer { .. }, b'\n') => Self::Trailer { is_empty: true },
            (Self::Trailer { is_empty }, b'\r') => Self::Trailer { is_empty },
            (Self::Trailer { .. }, _) => Self::Trailer { is_empty: false },
            _ => return None,
        };
        Some(Rest::Chunked(next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_ends_where_its_length_or_last_chunk_says() {
        for (rest, body) in [
            (Rest::Length(0), ""),
            (Rest::Length(5), "hello"),
            (Rest::CHUNKED, "0\r\n\r\n"),
            (Rest::CHUNKED, "5\r\nhello\r\n0\r\n\r\n"),
            (
                Rest::CHUNKED,
                "0A;x=1\r\n0\r\n\r\n12345\r\n00\r\nA: b\r\nC: d\r\n\r\n",
            ),
        ] {
            let sent = format!("{body}GET http://other.test/ HTTP/1.1\r\n\r\n");
            // However it was cut on the way.
            for step in [1, 3, sent.len()] {
                let mut left = rest;
                let taken: usize = sent.as_bytes().chunks(step).map(|c| left.take(c)).sum();
                assert_eq!(&sent[..taken], body, "in steps of {step}");
            }
        }
    }

    #[test]
    fn nothing_follows_a_chunk_that_makes_no_sense() {
        for wrong in [
            "GET /",
            "\r\n",
            "-1\r\n",
            "11111111111111111\r\n",
            "1\r\nabc",
        ] {
            let mut left = Rest::CHUNKED;
            left.take(wrong.as_bytes());
            assert_eq!(left.take(b"0\r\n\r\n"), 0, "{wrong}");
        }
    }
}
