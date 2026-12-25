# Using two networks at once

A device can be on Wi-Fi and on mobile data at the same time, but it uses only one of them. With a relay, SkyMux can use both. Their speeds add up, and when one stops, downloads carry on over the other.

It is off until you turn it on, because mobile data usually costs money.

## On an Android phone

With Boost set up, open Settings and turn on **Add mobile data**. Choose a monthly limit there. It starts at 500 MB. The same place shows how much was used this month.

- It works only beside Wi-Fi. Without Wi-Fi, your phone uses mobile data as always, and that isn't counted here.
- It is never used in flight mode, while roaming or with Data Saver on.
- SkyMux first checks whether the Wi-Fi looks like a plane's, and leaves mobile data off if it does or if the answer is unclear. It doesn't know every airline, so turn on flight mode when you fly.
- Your provider counts in its own way, so its number can differ.

## On a computer

```sh
./target/release/skymux connect --also-use en7 --also-use-limit 500
```

- `--also-use` is the interface name of the second network. Connect the phone with a cable and turn on its hotspot, then look for the new name in `ifconfig` on a Mac or `ip link` on Linux.
- `--also-use-limit` is the most data to use on it, in megabytes, until you start SkyMux again. It is 500 unless you change it. SkyMux stops a little before the limit, because some data is already on its way.

The status at <http://127.0.0.1:19840/status> shows under `extra_network` whether it is on and how much it has used. The count includes an estimate of what packets add, chosen to come out slightly high rather than too low.

## When it uses the second network

- **Pages** go wherever they arrive sooner.
- **Large downloads and uploads** use the second network only for what the first one can't carry at that moment.
- **When nothing much is happening**, SkyMux closes its connections there after two minutes, and opens them again once the device moves 64 KB within two seconds.

A slow network can hold up a fast one, because the parts of a page or file are used in order. SkyMux sends something over the slower network only if it should arrive sooner that way. It also sends late parts again over the faster one.

## What it gained

Simulated links on one Linux machine with 4 cores, medians of 5 runs, on 23 December 2026. Pages were loaded in Chrome. Times are in seconds, and each cell is first network alone / second network alone / both.

| First network + second network | 10 MB download | Page: first text | Page: finished |
| --- | --- | --- | --- |
| 10 Mbps home + 15 Mbps hotspot | 9.1 / 5.9 / **4.0** | 0.81 / 0.54 / **0.54** | 2.5 / 1.7 / **1.4** |
| Weak Wi-Fi (8 Mbps, 2% loss, pauses) + 40 Mbps | 15.8 / 2.4 / **2.2** | 0.86 / 0.35 / **0.31** | 3.8 / 0.82 / **0.80** |
| Satellite (6 Mbps, 600 ms) + 40 Mbps | 22.0 / 2.3 / **2.5** | 4.9 / 0.32 / **0.36** | 8.2 / 0.77 / **0.86** |
| 12 Mbps cafe + 2 Mbps | 7.5 / not run / **7.5** | 0.57 / not run / **0.54** | 2.0 / not run / **1.9** |
| 150 Mbps home + 0.6 Mbps | 0.69 / not run / **0.68** | 0.20 / not run / **0.19** | 0.33 / not run / **0.34** |

Two networks of similar speed gain the most. When one is far better, you get about what the better one gives alone, at worst about 0.1 s behind in these runs.

When the first network went silent 3 seconds into a 20 MB download, the download paused for 0.3 to 1.3 seconds (medians on the first three pairs) and finished. Without the second network it was still stuck 70 seconds later (3 runs each).

These are simulations. None of this has been tried on a real phone, on a Mac or with real mobile data yet.

## What to know

- Both networks have to be yours to use. SkyMux doesn't pose as several devices, so it doesn't get around a provider's limits.
- The relay sees your address on both networks, and that they belong to the same person.
- Without a relay it doesn't work, because something has to put the two halves together.
