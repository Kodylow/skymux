//! Reading the head of an HTTP/1 message, the first line and the headers.

/// The first line and headers of a request or response.
///
/// Header names keep the sender's capitals; look them up with [`Head::header`]. Repeated headers are
/// all in [`Head::headers`], so code that must refuse a repeat can.
#[derive(Debug, Clone)]
pub struct Head {
    text: String,
    len: usize,
}

impl Head {
    /// `None` until the blank line that ends the head has arrived.
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        Some(Self {
            text: String::from_utf8_lossy(&raw[..end]).into_owned(),
            len: end + 4,
        })
    }

    /// Where the body starts in the bytes this was parsed from.
    pub fn body_start(&self) -> usize {
        self.len
    }

    /// A request's method and target.
    pub fn request(&self) -> Option<(&str, &str)> {
        let mut words = self.text.lines().next()?.split_whitespace();
        Some((words.next()?, words.next()?))
    }

    /// A response's status code. `None` when this is not an HTTP/1 response.
    pub fn status(&self) -> Option<u16> {
        let mut words = self.text.lines().next()?.split_whitespace();
        words.next()?.strip_prefix("HTTP/1.")?;
        words.next()?.parse().ok()
    }

    /// Every header in order, without the spaces around names and values.
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.text
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim(), value.trim()))
    }

    /// The first header called `name`, whatever its capitals.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    pub fn is_chunked(&self) -> bool {
        self.header("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().ends_with("chunked"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_the_whole_head_and_leaves_the_body_alone() {
        let raw =
            b"POST /pair/claim HTTP/1.1\r\nHost: a\r\nX-Two: 1\r\nx-two: 2\r\n\r\nX-Two: 3\r\n";
        for cut in 0..raw.len() - 10 {
            assert!(Head::parse(&raw[..cut]).is_none(), "{cut}");
        }
        let head = Head::parse(raw).unwrap();
        assert_eq!(head.request(), Some(("POST", "/pair/claim")));
        assert_eq!(head.status(), None);
        assert_eq!(head.header("HOST"), Some("a"));
        assert_eq!(head.header("x-two"), Some("1"));
        assert_eq!(head.headers().count(), 3);
        assert_eq!(&raw[head.body_start()..], b"X-Two: 3\r\n");
    }

    #[test]
    fn reads_responses_and_refuses_other_protocols() {
        let parse = |raw: &str| Head::parse(raw.as_bytes()).unwrap();
        let ok = parse("HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, Chunked\r\n\r\n");
        assert_eq!((ok.status(), ok.is_chunked()), (Some(200), true));
        assert_eq!(parse("HTTP/1.0 404\r\n\r\n").status(), Some(404));
        assert_eq!(parse("SSH-2.0-OpenSSH 200\r\n\r\n").status(), None);
        assert_eq!(parse("\r\n\r\n").request(), None);
    }
}
