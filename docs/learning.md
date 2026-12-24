# How SkyMux learns from everyday use

Nobody knows in advance which settings are fastest on every kind of network. So SkyMux finds out while people use it. Devices whose owners agreed try small changes, the relay adds up the results, and what works best goes out to every device. Nobody has to steer it.

Sharing is off until you say yes. The Android, iPhone and Mac apps ask once, when Boost first works, and have a switch in Settings. On a computer without the app:

```sh
skymux share on      # or off; a running SkyMux follows within seconds
```

Better settings reach your device either way. The Mac app and the command share one choice.

## What happens

1. The relay picks one change to try, such as sending a little faster after a pause, for one distance to the relay: near, regional, far or satellite.
2. A sharing device uses the old settings for about 40 seconds and the new ones for about 40 seconds, in random order, while its owner browses. It loads nothing extra for this. A turn needs at least 12 answers to count, and comparisons stop during calls and while a second network is in use.
3. The device tells the relay how much sooner a page would have opened.
4. At first, one in ten sharing devices tries the change. After 40 comparisons, all of them may.
5. The change becomes the best setting for everyone when the odds against luck are 100 to 1. If it gains less than about 3%, or does harm, it is dropped, and the next one gets its turn. Nothing is decided before at least 20 people had a say.
6. A quarter of the sharing devices keep comparing the best settings with SkyMux's own. If those turn out better after all, everyone goes back to them.

## What is shared

One result looks like this, and has no other fields:

```json
{"trial":{"trial":7,"gain":0.12,"speed":"under_10_mbps"}}
```

It says which trial it was, how the two sides compared, and roughly how fast large downloads were. The trial says roughly how far away the relay is. There are no sites, pages, Wi-Fi names, addresses or places in it, and the relay refuses a result with anything else in it.

When you run `skymux fix`, or **Fix slow internet** in the Android app, a sharing device also keeps what it found, and sends it the next time it is connected to its relay:

```json
{"checkup":{"slowest":"line_loss","tried":"turn_on_boost","without":6.5,"with":3.0}}
```

That is the name of the slowest part, the fix that was tried, and the seconds a test page took without and with it, in half seconds. The names come from a fixed list. If you named a website, it isn't in there. At most five of these wait on your device, and `skymux share off` or changing to another relay deletes them.

The relay adds results up and doesn't store single ones. While a trial runs, it remembers who took part and the average of their last results, so that nobody has more say than others. That is only in memory, and is gone when the trial ends or the relay restarts. It also remembers for a month which checks it has counted from whom, in memory too, because the same finding counts once per person, and at most three a day. A result travels over the same connection as your traffic, so whoever runs the relay could tell who sent it at that moment.

## What a few dishonest people can do

Judged are people, not results. Four comparisons of one person make one say, a say can't claim more than a 30% gain or loss, and nobody has a second one until others had theirs on average. The relay also ignores results that come faster than a real device makes them, and tells devices of new settings at most once an hour.

A few people can still nudge the result, by as much as their share of everyone who takes part. In a simulation where every change does harm, 3 liars among 30 people got changes through that made pages up to 1.7% slower. Among 100 people it was up to 0.8%. A good change can also be held up. Nobody can get past the limits below.

## What the relay can change on a device

Eight numbers that say how fast to send and how much to queue, each within fixed limits that are part of the app (`crates/skymux-proto/src/tuning.rs`). A set with an unknown name or a number outside its limits is refused as a whole. The relay can't send code, addresses or anything else this way.

What it sends is signed, and a device believes only the first key it saw from that relay until the last message has run out. An older message is refused. If a device hears nothing new for 14 days, it goes back to its own settings.

## How many people it takes

In simulations where one change in six helps, with four comparisons a day from each person, counting only people at the same distance from the relay:

| People who share | First improvement for everyone | Faster after 90 days |
| --- | --- | --- |
| 30 | day 66 | 3.6% |
| 100 | day 22 | 9.5% |
| 300 | day 5 | 11.8% |

With fewer than 20 people at one distance, nothing ever changes for everyone. None of the 230 changes that these runs kept was in truth a step back. Where every possible change does harm, 5 were kept by mistake in 120 runs, and the worst made pages 1.1% slower.

These numbers come from `learning_people`, which simulates people, not networks. How much there really is to gain is not known yet: the simulation assumes it.

```sh
cargo run --release -p skymux-eval --example learning_people -- --noise 0.3 --worlds 40
```

With 30 real clients on simulated links (40 ms, 1% loss, 5 and 20 Mbps, on one Linux machine with 4 cores, 24 December 2026), the relay found and kept its first improvement by itself after 215 seconds and 214 comparisons. Pages opened about 12% sooner. The clients compared nonstop there, which people don't, and 10 people and 2 comparisons a say were enough for a decision. To run it on Linux as root:

```sh
cargo run --release -p skymux-eval --example field_trial -- --phones 30 --seconds 400 --turn 10 --rtt 40 --loss 1 --mbps 5,20 --people 10 --seed 21
```

## If you run a relay

It learns by itself, and keeps what it learned in the database if `DATABASE_URL` is set, or until it restarts. To see trials and decisions:

```sh
curl -s -H "Authorization: Bearer $(cat relay-token)" https://relay.example.com/debug/learning
```

Under `checkups` it lists what slowed people down, starting with the cause they still lose most time to after SkyMux tried to help. That is where work on SkyMux helps most.

Set `SKYMUX_LEARNING=off` to turn it off. Changing the relay's token also changes the key it signs with, so devices ignore what it learns until they are paired again or up to 14 days have passed.
