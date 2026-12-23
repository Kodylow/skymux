/// The proxy auto-config script that sends browser traffic to the local HTTP proxy.
///
/// Sign-in pages and local addresses skip the proxy, and browsers go direct when the proxy is gone.
/// `proxy_host` must already be a plain host name or address, because it is written into the script.
pub fn proxy_pac(proxy_host: &str, proxy_port: u16) -> String {
    format!(
        r#"function FindProxyForURL(url, host) {{
  if (isPlainHostName(host) ||
      shExpMatch(host, "localhost") ||
      shExpMatch(host, "127.*") ||
      shExpMatch(host, "10.*") ||
      shExpMatch(host, "192.168.*") ||
      shExpMatch(host, "172.16.*") ||
      shExpMatch(host, "*.local") ||
      dnsDomainIs(host, "captive.apple.com") ||
      dnsDomainIs(host, "connectivitycheck.gstatic.com") ||
      dnsDomainIs(host, "clients3.google.com") ||
      dnsDomainIs(host, "msftconnecttest.com") ||
      shExpMatch(host, "*.gogoinflight.com") ||
      shExpMatch(host, "*.viasat.com") ||
      shExpMatch(host, "*.panasonic.aero") ||
      shExpMatch(host, "*.inflightinternet.com") ||
      shExpMatch(host, "*.aainflight.com") ||
      shExpMatch(host, "*.unitedwifi.com") ||
      shExpMatch(host, "*.deltawifi.com")) {{
    return "DIRECT";
  }}
  return "PROXY {proxy_host}:{proxy_port}; DIRECT";
}}
"#
    )
}
