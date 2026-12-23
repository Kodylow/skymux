# Running SkyMux on Replit

## Try the demo

Click **Run**. The first run installs Rust 1.89, so it takes longer. When it is ready, Preview shows the SkyMux website on port 5000, with the dashboard at `/flight-deck`.

The demo sends traffic over a simulated 600 ms satellite link and freezes a connection now and then, so you can watch SkyMux recover. It does not speed up your own browsing.

## Host a relay

1. In **Tools > Secrets**, set `SKYMUX_AUTH_TOKEN` to the output of `openssl rand -hex 32`.
2. Publish the project on a Reserved VM. With the token set, a published project starts as a relay.
3. Open `https://your-app.replit.app/health`. The reply starts with `{"ok":true`.
4. [Connect your devices](docs/self-hosting.md#4-connect-your-devices) using that address.

To run a relay in the workspace instead, also set `SKYMUX_MODE` to `relay-ws`.

To publish the privacy policy at `/privacy`, set `SKYMUX_SUPPORT_EMAIL` in **Tools > Secrets** to a contact address. Until then the page returns 404 and the website does not link to it.

## Modes

Set `SKYMUX_MODE` to choose one.

| Mode | What it runs |
| --- | --- |
| `geo-demo` (default) | Relay, client and simulated satellite link |
| `demo` | Local relay and client, with no added delay |
| `relay-ws` | A real relay. Needs `SKYMUX_AUTH_TOKEN` |

In the demo modes only port 5000 is public, and it offers the website and a limited dashboard, not the proxy. Certificates are created in `.cache/` for each run and removed on a normal exit.

## Check your changes

```bash
RUSTUP_TOOLCHAIN=1.89.0 ./scripts/gate.sh
```

See [Development](docs/development.md) for what it runs and [Benchmarks](docs/benchmarks.md) for speed tests. The Mac and iOS apps cannot be built on Replit.
