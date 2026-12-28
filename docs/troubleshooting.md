# Troubleshooting

## Websites are slow

Turn SkyMux and other VPNs off, then run `skymux fix`. Add the address of a website if only that one is slow. It takes about half a minute, longer on a slow connection, and up to 60 MB of data.

If SkyMux itself is set up wrong, it says so first. Then it names the slowest part and says what you can do about it. Then it turns on the SkyMux feature that fits, opens a test page three times with and without it, and shows both times. Nothing stays on afterwards. To try Boost, first [connect a relay](self-hosting.md) with `skymux connect`.

Change one thing, such as your place in the room, and run it again within two hours to see both results.

[How often it is right, and what it can't tell yet](benchmarks.md#finding-the-cause-of-slow-internet).

## Nothing loads

1. Turn SkyMux off and open any website. If the airline's sign-in page appears, sign in first, then turn SkyMux on.
2. If the Wi-Fi works without SkyMux, check your relay: `curl https://relay.example.com/health` should answer with `"ok":true`. If it does on the server but not from elsewhere, open port 443 for incoming TCP in your cloud provider's firewall.
3. If the relay does not answer, use Direct Mode on Android, or turn SkyMux off.

If a laptop has no internet after SkyMux stops, its proxy is still set. Run `skymux macos-proxy off` on a Mac. Elsewhere, remove the proxy in your network settings.

## Some sites fail but others work

With default settings a relay only carries secure sites on port 443. Pages that start with `http://`, or use another port, fail. Try the `https://` address.

## The 6-digit code is rejected

Codes work once and last 5 minutes. Restarting the relay cancels them, and so do 20 wrong guesses. Make a new one with `skymux pair`.

## "Too many attempts"

After 5 wrong codes or passes from one address, the relay refuses more from it for a while: 1 second at first, up to 1 minute. Wait, then try again. Devices that are already connected are not affected.

If people are blocked by someone else's mistakes, the relay is counting everyone behind its proxy as one address. [Set `SKYMUX_TRUSTED_PROXIES`](self-hosting.md#count-each-visitor-separately).

## Terminal messages

| Message | What to do |
| --- | --- |
| `a relay needs a secret token` | Set `SKYMUX_AUTH_TOKEN` or pass `--auth-token-file` |
| `relay auth token is too short` | Make one with `openssl rand -hex 32` |
| `refusing to send a token … without encryption` | Use the relay's `https://` address |
| `another app is using …` | Quit that app, which may be another SkyMux, or choose another port with the option the message names |
| `Permission denied` when a relay starts | The user running it cannot read `relay.key`, or port 443 needs `sudo` |
| `… is open to other devices` | Use an address that starts with `127.0.0.1`. SkyMux serves only the device it runs on |

In a terminal, `skymux connect` stops and says so if the relay refuses the token. Run `skymux fix --setup-only` to check each step.

## An app is not faster

SkyMux helps apps that use the system proxy, which includes browsers. Voice and video calls, games and other UDP traffic go around it, except [on Android](calls.md). On a fast connection you may see no difference.

To check, open the status page at <http://127.0.0.1:19840> on the computer that runs `skymux connect`. When nothing loads, it says whether the Wi-Fi or SkyMux is the cause.

## Report a problem

[Open an issue](https://github.com/Kodylow/skymux/issues) with your device, SkyMux version, airline and what happened. Logs can include the names of networks and relays, so read them first, and never post a token, pass code or `pair.json`.
