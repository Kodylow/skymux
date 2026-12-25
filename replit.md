# Running SkyMux on Replit

## Try the demo

Click **Run**. The first run installs Rust, so it takes longer. When it is ready, Preview shows the SkyMux website on port 5000, with the dashboard at `/flight-deck`.

The demo sends traffic over a simulated 600 ms satellite link and freezes a connection now and then, so you can watch SkyMux recover. It does not speed up your own browsing.

## Host a relay

1. In **Tools > Secrets**, set `SKYMUX_AUTH_TOKEN` to the output of `openssl rand -hex 32`.
2. Publish the project on a Reserved VM. With the token set, a published project starts as a relay.
3. Open `https://your-app.replit.app/health`. The reply contains `"ok":true`.
4. [Connect your devices](docs/self-hosting.md#connect-your-devices) using that address.

People can open pages [in Express](docs/how-it-works.md#express-pages) through this relay, one page at a time, and the relay can read those pages. On a computer it also loads the text of up to 12 that each one links to, unless the reader turns that off, and can read those too. To leave that out, set `SKYMUX_EXPRESS_PAGES` to `false` in **Tools > Secrets**.

People who have no SkyMux can [read pages on the website](docs/self-hosting.md#reading-without-skymux), at `/read`, if you set `SKYMUX_VISITOR_PAGES_PER_DAY` to a number such as `2000` in **Tools > Secrets**. You pay for the traffic, about 0.3 MB a page. It is off until then. Also set `SKYMUX_TRUSTED_PROXIES` ([Tell your users apart](#tell-your-users-apart)), or all visitors together get the share of one address: a quarter of the number.

To run a relay in the workspace instead, also set `SKYMUX_MODE` to `relay-ws`.

To publish the privacy policy at `/privacy`, set `SKYMUX_SUPPORT_EMAIL` in **Tools > Secrets** to a contact address. Until then the page returns 404 and the website does not link to it. The address also appears on the pricing page, with a promise to refund a Flight Pass within 7 days.

To refund one, find the payment in Stripe by the buyer's email and refund the whole amount. The pass ends by itself if it is still running.

### Read and delete problem reports

Reports people send from the apps are stored in the project's PostgreSQL database, so add one in Replit before you publish. Without a database they are lost at every restart. They are deleted after 30 days, and only the 500 newest are kept.

```bash
curl -H "Authorization: Bearer $SKYMUX_AUTH_TOKEN" https://your-app.replit.app/debug/reports
```

If someone asks you to delete theirs, use the reference they saw after sending it:

```bash
curl -X DELETE -H "Authorization: Bearer $SKYMUX_AUTH_TOKEN" https://your-app.replit.app/debug/reports/BUG-1A2B3C4D
```

### Tell your users apart

Replit's HTTPS front end sits between your users and the relay, so the relay sees them all as one address. They then share one set of limits on pairing attempts, unknown passes and checkout. Valid tokens keep working either way. To limit each user separately, tell the relay which proxies to trust. Replit does not document how many there are, so ask your relay:

1. Publish the relay. In a terminal on your computer, set two variables, using your own address. Paste the token when asked; it does not show.

   ```bash
   RELAY=https://your-app.replit.app
   read -rs TOKEN
   ```

2. Ask how your request arrived:

   ```bash
   curl -s -H "Authorization: Bearer $TOKEN" $RELAY/debug/proxy
   ```

3. Repeat step 2 a few times. If `suggested_trusted_proxies` is the same each time, add that value in **Tools > Secrets** as `SKYMUX_TRUSTED_PROXIES`. It is probably `hops:2`. If it changes or is `null`, leave the setting out.
4. Publish again, then check it with a made-up address:

   ```bash
   curl -s -H "Authorization: Bearer $TOKEN" -H "X-Forwarded-For: 203.0.113.99" $RELAY/debug/proxy
   ```

   `limits_apply_to` must be your own public address, the first entry you saw in `x_forwarded_for` in step 2. If it is `203.0.113.99`, remove the setting, because visitors could make up addresses to avoid the limits. Ignore the suggestion in this reply, because the made-up address throws it off.

The page needs the relay's main token and describes only the request you send, never a visitor's.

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
./scripts/gate.sh
```

See [Development](docs/development.md) for what it runs and [Benchmarks](docs/benchmarks.md) for speed tests. The Mac and iOS apps cannot be built on Replit.
