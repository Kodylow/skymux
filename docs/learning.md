# How SkyMux learns from everyday use

Nobody knows in advance which settings are fastest on every kind of network. So SkyMux finds out while people use it. Devices whose owners agreed try small changes, the relay adds up the results, and what works best goes out to every device. Nobody has to steer it.

Sharing is off until you say yes. The Android app asks once, when Boost first works, and has a switch in Settings under **Help**. On a computer:

```sh
skymux share on      # or off; it counts from the next `skymux connect`
```

Better settings reach your device either way. The iPhone app doesn't ask yet, so it never shares. The Mac app has no switch yet, but follows what you chose with the command.

## What happens

1. The relay picks one change to try, such as sending a little faster after a pause, for one distance to the relay: near, regional, far or satellite.
2. A sharing device uses the old settings for about 40 seconds and the new ones for about 40 seconds, in random order, while its owner browses. It loads nothing extra for this. A turn needs at least 12 answers to count, and comparisons stop during calls and while a second network is in use.
3. The device tells the relay how much sooner a page would have opened.
4. At first, one in ten sharing devices tries the change. After 40 comparisons, all of them may.
5. The change becomes the best setting for everyone when at least 20 people took part and the odds against luck are 100 to 1. If it gains less than about 3%, or does harm, it is dropped, and the next one gets its turn.
6. A quarter of the sharing devices keep comparing the best settings with SkyMux's own. If those turn out better after all, everyone goes back to them.

## What is shared

One result looks like this, and has no other fields:

```json
{"trial":{"trial":7,"gain":0.12,"speed":"under_10_mbps"}}
```

It says which trial it was, how the two sides compared, and roughly how fast large downloads were. The trial says roughly how far away the relay is. There are no sites, pages, Wi-Fi names, addresses or places in it, and the relay refuses a result with anything else in it.

The relay adds results up and doesn't store single ones. While a trial runs, it also keeps a scrambled code for each person who takes part, with a count, so that one person can't decide for everyone. The code is made anew for each trial and deleted when the trial ends. A result travels over the same connection as your traffic, so whoever runs the relay could tell who sent it at that moment.

## What the relay can change on a device

Eight numbers that say how fast to send and how much to queue, each within fixed limits that are part of the app (`crates/skymux-proto/src/tuning.rs`). A set with an unknown name or a number outside its limits is refused as a whole. The relay can't send code, addresses or anything else this way.

What it sends is signed, and a device believes only the first key it saw from that relay until the last message has run out. An older message is refused. If a device hears nothing new for 14 days, it goes back to its own settings.

## How many people it takes

In simulations where one change in six helps, with four comparisons a day from each person, counting only people at the same distance from the relay:

| People who share | First improvement for everyone | Faster after 90 days |
| --- | --- | --- |
| 30 | day 30 | 5.6% |
| 100 | day 11 | 10.5% |
| 300 | day 3 | 12.2% |

With fewer than 20 people at one distance, nothing ever changes for everyone. In the same simulations, 1 of 275 changes that were kept was in truth no improvement. When every possible change did harm, none was kept.

These numbers come from `learning_people`, which simulates people, not networks. How much there really is to gain is not known yet: the simulation assumes it.

```sh
cargo run --release -p skymux-eval --example learning_people -- --noise 0.3
```

With 30 real clients on simulated links (40 ms, 1% loss, 5 and 20 Mbps, on one Linux machine with 4 cores, 24 December 2026), the relay found and kept its first improvement by itself after 5 minutes and 322 comparisons. Pages opened about 10% sooner. The clients compared nonstop there, which people don't. To run it on Linux as root:

```sh
cargo run --release -p skymux-eval --example field_trial -- --phones 30 --seconds 400 --turn 10 --rtt 40 --loss 1 --mbps 5,20 --people 10 --seed 21
```

## If you run a relay

It learns by itself, and keeps what it learned in the database if `DATABASE_URL` is set, or until it restarts. To see trials and decisions:

```sh
curl -s -H "Authorization: Bearer $(cat relay-token)" https://relay.example.com/debug/learning
```

Set `SKYMUX_LEARNING=off` to turn it off. Changing the relay's token also changes the key it signs with, so devices ignore what it learns until they are paired again or up to 14 days have passed.
