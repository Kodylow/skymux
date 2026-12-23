//! Names a host in a TLS client hello that was made without knowing it.

/// The extension that names the host.
const SERVER_NAME: u16 = 0;

/// Reads fields one after the other, and never past the end.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(taken)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    /// A field after its length, which takes one byte or two.
    fn short(&mut self) -> Option<&'a [u8]> {
        let len = self.take(1)?[0];
        self.take(len.into())
    }

    fn long(&mut self) -> Option<&'a [u8]> {
        let len = self.u16()?;
        self.take(len.into())
    }
}

fn put_long(out: &mut Vec<u8>, field: &[u8]) -> Option<()> {
    out.extend(u16::try_from(field.len()).ok()?.to_be_bytes());
    out.extend(field);
    Some(())
}

/// `record` with `host` as the name of the server, or `None` if it is not one TLS record that holds
/// a whole client hello which names a server. Everything else stays as it is, because the device
/// works out the same bytes to check the server's answer.
pub(super) fn with_server_name(record: &[u8], host: &str) -> Option<Vec<u8>> {
    let mut outer = Reader(record);
    let start = outer.take(3)?;
    let message = outer.long()?;
    if start[..2] != [0x16, 3] || !outer.0.is_empty() {
        return None;
    }
    let mut message = Reader(message);
    let head = message.take(4)?;
    let body = message.0;
    if head[0] != 1
        || head[1] != 0
        || body.len() != usize::from(head[2]) << 8 | usize::from(head[3])
    {
        return None;
    }
    let mut fields = Reader(body);
    fields.take(2 + 32)?;
    fields.short()?;
    fields.long()?;
    fields.short()?;
    let before = &body[..body.len() - fields.0.len()];
    let mut extensions = Reader(fields.long()?);
    if !fields.0.is_empty() {
        return None;
    }

    let mut renamed = Vec::with_capacity(record.len() + host.len());
    let mut named = false;
    while !extensions.0.is_empty() {
        let kind = extensions.u16()?;
        let content = extensions.long()?;
        renamed.extend(kind.to_be_bytes());
        if kind == SERVER_NAME {
            named = true;
            let mut name = vec![0];
            put_long(&mut name, host.as_bytes())?;
            let mut list = Vec::new();
            put_long(&mut list, &name)?;
            put_long(&mut renamed, &list)?;
        } else {
            put_long(&mut renamed, content)?;
        }
    }
    if !named {
        return None;
    }
    let mut message = before.to_vec();
    put_long(&mut message, &renamed)?;
    let len = u16::try_from(message.len()).ok()?;
    let mut out = start.to_vec();
    out.extend(len.checked_add(4)?.to_be_bytes());
    out.extend([1, 0]);
    out.extend(len.to_be_bytes());
    out.extend(message);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::client::ClientConnection;
    use rustls::server::Acceptor;
    use rustls::{ClientConfig, RootCertStore};
    use std::sync::Arc;

    fn hello() -> Vec<u8> {
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth();
        let name = "nobody.invalid".try_into().unwrap();
        let mut connection = ClientConnection::new(Arc::new(config), name).unwrap();
        let mut hello = Vec::new();
        connection.write_tls(&mut hello).unwrap();
        hello
    }

    #[test]
    fn a_server_reads_the_new_name() {
        for host in ["a.example", "a-much-longer-name.static.example.com"] {
            let renamed = with_server_name(&hello(), host).unwrap();
            let mut acceptor = Acceptor::default();
            acceptor.read_tls(&mut &renamed[..]).unwrap();
            let accepted = acceptor.accept().ok().flatten().expect("a whole hello");
            assert_eq!(accepted.client_hello().server_name(), Some(host));
        }
    }

    #[test]
    fn the_same_name_changes_nothing() {
        let hello = hello();
        assert_eq!(with_server_name(&hello, "nobody.invalid").unwrap(), hello);
    }

    #[test]
    fn anything_else_is_refused() {
        let hello = hello();
        for len in 0..hello.len() {
            assert_eq!(with_server_name(&hello[..len], "a.example"), None);
        }
        assert_eq!(
            with_server_name(&[&hello[..], &[0]].concat(), "a.example"),
            None
        );
        // No damage may cause a panic.
        for at in 0..hello.len() {
            let mut damaged = hello.clone();
            damaged[at] ^= 0xff;
            let _ = with_server_name(&damaged, "a.example");
        }
        assert_eq!(with_server_name(&hello, &"a".repeat(1 << 16)), None);
    }
}
