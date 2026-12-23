//! Reading DNS queries and writing the answers SkyMux can give by itself.

use std::net::{IpAddr, Ipv4Addr};

const HEADER: usize = 12;
const MAX_NAME: usize = 253;
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_SVCB: u16 = 64;
const TYPE_HTTPS: u16 = 65;
/// Seconds an app may keep a placeholder. Asking again costs nothing.
const TTL: u32 = 60;

#[derive(Clone, Copy)]
pub(crate) enum Code {
    Ok = 0,
    ServerFailed = 2,
    NoSuchName = 3,
}

pub(crate) struct Query<'a> {
    message: &'a [u8],
    question_end: usize,
    name: String,
    kind: u16,
}

pub(crate) enum Plan<'a> {
    /// Answer with the placeholder for this name.
    Placeholder(&'a str),
    Reply(Code),
    /// A record type only a real DNS server knows, such as TXT or SRV.
    Forward,
}

impl<'a> Query<'a> {
    /// `None` for anything but a standard query with one internet-class question.
    pub(crate) fn parse(message: &'a [u8]) -> Option<Self> {
        let head: &[u8; HEADER] = message.first_chunk()?;
        let (is_reply_or_opcode, questions) = (head[2] & 0xf8, [head[4], head[5]]);
        if is_reply_or_opcode != 0 || questions != [0, 1] {
            return None;
        }
        let mut name = String::new();
        let mut at = HEADER;
        loop {
            let len = usize::from(*message.get(at)?);
            at += 1;
            if len == 0 {
                break;
            }
            // Longer values are compression pointers, which a question has no use for.
            if len > 63 {
                return None;
            }
            if !name.is_empty() {
                name.push('.');
            }
            for byte in message.get(at..at + len)? {
                // Anything unusual becomes a character `is_host_name` refuses.
                let c = char::from(byte.to_ascii_lowercase());
                name.push(if c == '.' { ' ' } else { c });
            }
            at += len;
        }
        let tail: &[u8; 4] = message.get(at..)?.first_chunk()?;
        if tail[2..] != [0, 1] {
            return None;
        }
        Some(Self {
            message,
            question_end: at + 4,
            name,
            kind: u16::from_be_bytes([tail[0], tail[1]]),
        })
    }

    pub(crate) fn plan(&self) -> Plan<'_> {
        if !is_public_host_name(&self.name) {
            // Reverse lookups and TXT records use names a host could not have.
            return match self.kind {
                TYPE_A | TYPE_AAAA | TYPE_SVCB | TYPE_HTTPS => Plan::Reply(Code::NoSuchName),
                _ => Plan::Forward,
            };
        }
        match self.kind {
            TYPE_A => Plan::Placeholder(&self.name),
            // No IPv6 here, and no HTTPS record: its address hints would skip the placeholder.
            TYPE_AAAA | TYPE_SVCB | TYPE_HTTPS => Plan::Reply(Code::Ok),
            _ => Plan::Forward,
        }
    }

    pub(crate) fn message(&self) -> &'a [u8] {
        self.message
    }

    pub(crate) fn reply(&self, code: Code) -> Vec<u8> {
        let mut out = self.message[..self.question_end].to_vec();
        out[2] = 0x80 | (self.message[2] & 0x01);
        out[3] = 0x80 | code as u8;
        out[6..HEADER].fill(0);
        out
    }

    pub(crate) fn reply_with_address(&self, addr: Ipv4Addr) -> Vec<u8> {
        let mut out = self.reply(Code::Ok);
        out[7] = 1;
        // The name, as a pointer to the question.
        out.extend_from_slice(&[0xc0, HEADER as u8]);
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&[0, 1]);
        out.extend_from_slice(&TTL.to_be_bytes());
        out.extend_from_slice(&[0, 4]);
        out.extend_from_slice(&addr.octets());
        out
    }
}

/// Whether `name` could be a site on the internet. An address written as a name is refused so
/// that it can't pass for one the user spelled out.
fn is_public_host_name(name: &str) -> bool {
    let valid = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'));
    let local = ["local", "localhost", "arpa", "invalid"]
        .iter()
        .any(|top| name.rsplit('.').next() == Some(*top));
    valid
        && !local
        && name.contains('.')
        && name.len() <= MAX_NAME
        && name.parse::<IpAddr>().is_err()
        // Firefox asks for this name to learn whether to bypass the system's DNS.
        && name != "use-application-dns.net"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, kind: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&kind.to_be_bytes());
        q.extend_from_slice(&[0, 1]);
        q
    }

    #[test]
    fn answers_an_address_query_byte_for_byte() {
        let q = query("Ab.io", 1);
        let parsed = Query::parse(&q).unwrap();
        assert!(matches!(parsed.plan(), Plan::Placeholder("ab.io")));
        let expected = [
            0xab, 0xcd, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0, // header
            2, b'A', b'b', 2, b'i', b'o', 0, 0, 1, 0, 1, // question, case kept
            0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 198, 18, 1, 0,
        ];
        assert_eq!(
            parsed.reply_with_address(Ipv4Addr::new(198, 18, 1, 0)),
            expected
        );
    }

    #[test]
    fn only_internet_host_names_get_a_placeholder() {
        for name in ["printer", "tv.local", "localhost", "192.168.1.1", "a b.com"] {
            let q = query(name, 1);
            let parsed = Query::parse(&q).unwrap();
            assert!(
                matches!(parsed.plan(), Plan::Reply(Code::NoSuchName)),
                "{name}"
            );
        }
        let q = query("example.com", 28);
        let v6 = Query::parse(&q).unwrap();
        assert!(matches!(v6.plan(), Plan::Reply(Code::Ok)));
        let q = query("_sip._tcp.example.com", 33);
        let srv = Query::parse(&q).unwrap();
        assert!(matches!(srv.plan(), Plan::Forward));
    }

    #[test]
    fn malformed_queries_are_refused_without_panicking() {
        let good = query("www.example.com", 1);
        for len in 0..good.len() {
            assert!(Query::parse(&good[..len]).is_none(), "accepted {len} bytes");
        }
        for at in 0..good.len() {
            for value in 0..=255 {
                let mut bad = good.clone();
                bad[at] = value;
                if let Some(q) = Query::parse(&bad) {
                    q.plan();
                    q.reply(Code::ServerFailed);
                }
            }
        }
    }
}
