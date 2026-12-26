# Calls and video on bad Wi-Fi

SkyMux makes calls clearer on a link that loses data, and keeps a download from ruining them. It can't make a satellite closer, and it doesn't get around an airline that blocks calls.

This is about Android, where SkyMux handles every app's traffic. On a Mac, an iPhone or the command line, calls go past SkyMux.

## What to expect from a call

**On a satellite far away, you will talk over each other.** A signal needs about 600 ms to go to a geostationary satellite and back, and nothing can shorten that. The other person's answer always comes at least that much later. The telephone world's own guide, [ITU-T G.114](https://www.itu.int/rec/T-REC-G.114-200305-I/en), advises networks to stay below 400 ms one way, which such a link only just does. Take turns, as on a radio, and it works. On low satellites such as Starlink, the delay is short enough not to notice.

**Many airlines don't allow it.** Most ban voice and video calls in flight, even where the Wi-Fi could carry them, and some block them. Listen in, turn the microphone off, or type. SkyMux respects a block; see [below](#it-does-not-get-around-a-block).

## What SkyMux does

### Leaves room, with any relay

SkyMux notices a call by its steady stream of small packets both ways. While it lasts, both the phone and the relay send everything else a little slower than the link could take, so that the call doesn't wait behind it. Downloads get back to full speed about 10 seconds after the call.

This needs nothing from you. It covers what goes through the relay, not what other passengers do. SkyMux opens no [nearby sites](how-it-works.md#sites-closer-than-the-relay) directly while a call lasts, but a download that began that way before keeps its speed.

### Repairs lost sound, with a relay that carries calls

Voice packets are small, so SkyMux sends each one a second time inside a later packet, but only while packets are getting lost. Asking for a lost packet again would take a satellite round trip, and by then its moment in the conversation is over.

Pictures are not sent twice. A version that added repair data for them was built and tried: it cut the picture's data rate by half and saved no freezes, so it was dropped.

This part is off until the relay's operator turns it on, because it needs a UDP port that is open to the internet:

- **With the install command,** open UDP port 8446 in your cloud provider's firewall and add `--calls`. See [Host your own relay](../deploy/README.md#calls).
- **By hand,** start the relay with `--calls-listen 0.0.0.0:8446`.
- **On Replit and similar platforms,** it isn't possible, because they carry only web traffic. Calls then go straight out, and leaving room still works.

If the UDP port can't be reached, calls go straight out as if the relay had none.

## Who can hear you

- Between the phone and the relay, everything about the call is encrypted a second time, with keys made fresh for each session. The Wi-Fi network sees only that you exchange packets with your relay.
- Inside is what the call app sent. Apps such as Signal and WhatsApp encrypt it between the people in the call, and SkyMux can't open that. An app that doesn't encrypt its calls can be overheard at the relay, as it can on any network on the way.
- The relay can tell which addresses you exchange calls with, when, and how much.
- The others in the call, and the app's servers, see the relay's address in place of yours.

## It does not get around a block

SkyMux sends the first packets of a call both ways, directly and through the relay. It uses the relay only once an answer has come directly, and each server that call apps meet at has to answer by itself. During the call it keeps asking directly every few seconds, and stops using the relay when the answers stay away. If the relay is silent too, the whole connection is gone, as in a tunnel. Then the call waits for the relay, because a meeting server knows it by the relay's address. If the network blocks the call, it stays blocked, as without SkyMux. After you change networks, a call starts over directly.

This works with apps that begin calls the standard way (STUN), which covers calls in web browsers and many call apps. Calls of other apps, and games, always go straight out.

## Video

Streaming video goes through the relay like any website, unless it comes from [closer than that](how-it-works.md#sites-closer-than-the-relay), and gains from its steady connection. The player decides about quality and how far ahead it loads. SkyMux doesn't hold video back or speed it up on its own.

## Measurements

Two copies of Chrome called each other over simulated links on 23 December 2026, one behind SkyMux's Android engine running on Linux. Each number is the median of three 30-second stretches. Nothing here was measured on a plane, on a real phone or with another call app.

"Sound made up" is the share of sound that never arrived in time, so Chrome had to invent something to fill the gap.

| Voice call, what the phone hears | Without SkyMux | With a relay that carries calls |
| --- | ---: | ---: |
| 600 ms, 1% of packets lost | 1.1% made up | 0% |
| 760 ms, 6% lost | 5.2% made up | 0% |
| 600 ms, 3% lost, about 4 in a row | 3.6% made up | 1.5% |

The person on the ground heard the same improvement. In return, sound waits about 35 ms longer before it plays, and on the first link the call connected 0.4 s later.

| Camera call beside a large download on the phone | Without SkyMux | With a relay that carries calls |
| --- | ---: | ---: |
| 600 ms, 1% lost: sound made up | 0.5% | 0% |
| Picture the phone gets | 330 kbps | 120 kbps |
| Everything the phone receives | 1.3 Mbps | 4.0 Mbps |
| 760 ms, 6% lost: sound made up | 4.7% | 0.1% |
| Picture the phone gets | 400 kbps | 170 kbps |
| That picture stood still, of 30 s | 0 s | 6 s |

So the voice is clearer and the download faster, but **the picture is worse than without SkyMux while a large download runs.** For the best picture, pause the download. In calls without a download on the 6% link, the phone got as good a picture as without SkyMux.

| Video, 45 seconds | Without SkyMux | With a relay |
| --- | ---: | ---: |
| 600 ms, 1% lost: stood still, three tries | 2.7, 0.1 and 10.2 s | 0, 0 and 0.9 s |
| Average height of the picture | 234 lines | 425 lines |
| 760 ms, 6% lost: first picture | 11 s, 13 s and never | 6, 5 and 4 s |

The video was a test stream in an ordinary web player (hls.js), with 234 to 1080 lines to choose from.
