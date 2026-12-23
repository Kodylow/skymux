# Run your own relay

A relay is one program on a server with a fast connection. You can use any small Linux server, or a host that gives your app an HTTPS address. Set it up and test it before you fly.

## 1. Build it

You need [Rust](https://rustup.rs) 1.88 or newer and a C compiler.

```bash
git clone https://github.com/Kodylow/skymux
cd skymux
cargo build --release --bin skymux
```

## 2. Start it

```bash
umask 077
openssl rand -hex 32 > relay-token
./target/release/skymux relay --listen 127.0.0.1:5000 --auth-token-file relay-token
```

`relay-token` is the password to your relay. Keep it private.

## 3. Give it an HTTPS address

The relay speaks plain HTTP, so it needs something in front that handles HTTPS and passes WebSockets through.

**On your own server,** [Caddy](https://caddyserver.com) does this and gets a certificate for you. Point your domain at the server, open ports 80 and 443, and use this `Caddyfile`:

```
relay.example.com {
	reverse_proxy 127.0.0.1:5000
}
```

**On an app host** that provides HTTPS, set `SKYMUX_AUTH_TOKEN` as a secret, leave out `--listen`, and start `skymux relay`. It listens on the port in `PORT`, or 8080 if there is none. For Replit, see [Running on Replit](../replit.md).

Check it from another machine:

```bash
curl https://relay.example.com/health
```

The reply starts with `{"ok":true`.

### Count each visitor separately

The relay limits wrong pairing codes, unknown passes and checkout attempts by address. Behind a proxy, everyone appears to come from the proxy's address and shares one limit. Valid tokens keep working either way. If other people use your relay, set `SKYMUX_TRUSTED_PROXIES` where you start it:

| Your proxy | Value |
| --- | --- |
| Caddy or similar, on the same server or private network | `private` |
| A service that publishes its addresses, such as Cloudflare | Its address ranges, separated by commas |
| A known number of proxies, when nobody can reach the relay without passing through them | `hops:` and the number, such as `hops:2` |

A wrong value lets visitors make up addresses and avoid the limits. To see what the relay suggests for a request you send yourself:

```bash
curl -s -H "Authorization: Bearer $(cat relay-token)" https://relay.example.com/debug/proxy
```

For Replit, follow [these steps](../replit.md#tell-your-users-apart).

## 4. Connect your devices

**Android and Mac:** make a 6-digit code, then enter it in the app with your relay's address. It works once and lasts 5 minutes.

```bash
./target/release/skymux pair \
  --relay https://relay.example.com --auth-token-file relay-token
```

The code gives the device your relay's token. To remove a device later, change the token and pair the others again.

**Terminal:** make another code, then use it once. After that, `skymux connect` on its own is enough.

```bash
./target/release/skymux connect 482-917 --relay https://relay.example.com
```

If something doesn't work, run `skymux doctor` on that computer.

## Use certificates instead of a token

This connects straight to the relay on port 443, with no web server in front.

```bash
# On the server
./target/release/skymux keygen --out-dir ./pki --san relay.example.com
sudo ./target/release/skymux relay --listen 0.0.0.0:443 \
  --ca-cert ./pki/ca.crt --cert ./pki/relay.crt --key ./pki/relay.key
```

Copy only `ca.crt`, `client.crt` and `client.key` to the laptop. Anyone with `ca.key` can create new clients, so keep it off other devices. Certificates cannot be revoked one at a time; to remove a device, run `keygen` again and replace them all.

```bash
# On the laptop: check the connection, then start
./target/release/skymux doctor --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt --cert ./pki/client.crt --key ./pki/client.key

./target/release/skymux connect --relay relay.example.com:443 \
  --server-name relay.example.com \
  --ca-cert ./pki/ca.crt --cert ./pki/client.crt --key ./pki/client.key
```

`skymux pair --bundle` puts the same files into one bundle for the Advanced section of the Android app:

```bash
./target/release/skymux pair --bundle --relay relay.example.com:443 \
  --server-name relay.example.com --pki-dir ./pki --out pair.json
```

`pair.json` contains a private key. Delete it once you have imported it.

## Set the Mac proxy from the terminal

The Mac app does this for you. From the terminal, `--whole-mac` sends all of the Mac's traffic through SkyMux and puts your own proxy settings back when SkyMux stops, even if it crashes:

```bash
./target/release/skymux connect --whole-mac
```

It changes the network you are using when SkyMux connects. If you switch between Wi-Fi and Ethernet, run it again.

## Share one connection with other devices

A laptop can share SkyMux with phones on the same Wi-Fi. Add these to `skymux connect`:

```bash
  --lan-share --allow-insecure-control-http \
  --control-auth-token "$(openssl rand -hex 32)"
```

The terminal prints a proxy username and password. On the phone, set the Wi-Fi proxy to the laptop's address and port 8080.

**The username and password cross the Wi-Fi unencrypted.** Someone else on the network could read them and use your connection. Websites stay encrypted. Share only on a network you trust, such as your own hotspot, not open cabin Wi-Fi.

## Settings

Run `skymux relay --help` for every option.

| Option | Default | Notes |
| --- | --- | --- |
| `--max-connections` | 256 | Each phone or computer uses 8 |
| `--allow-edge-tls` | off | [Lets the relay read Edge requests](how-it-works.md#what-the-relay-can-see) |
| `--express-pages` | off | [Loads Express pages](how-it-works.md#express-pages). The relay can read those pages, and only those. Also `SKYMUX_EXPRESS_PAGES=true` |
| `--allow-private` | off | Lets clients reach the server's private network. Leave it off |

## Docker and systemd

`deploy/` has a Dockerfile and a systemd unit for the certificate relay. Neither works as it stands: the Dockerfile's Rust 1.86 is too old to build SkyMux, and both run as a user that cannot read the `relay.key` made by `keygen`. Use the commands above for now.
