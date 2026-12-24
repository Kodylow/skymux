# Recordings of real connections

Measurements that other people made on real planes, cars, trains and Wi-Fi, in one format. Put any program behind one of them (Linux, as root):

    cargo build --release -p skymux-eval --bin skymux-dev
    sudo target/release/skymux-dev link eval/recordings/plane-geo.jsonl --id geo-206433-1703338059 -- bash

Inside, this machine is at `$SKYMUX_GROUND`, so a relay that listens on `0.0.0.0` here is `connect --relay $SKYMUX_GROUND:8444` there. `--internet 1.1.1.1` lets the program reach the internet, with that name server. `--from SECONDS` starts at another moment, `--seed` loses other packets, `--whole-tcp` leaves out the plane's own TCP equipment, `--report FILE` writes how much was carried and lost. Several links can run at once.

A file made by `skymux record` works in place of a list: `skymux-dev link ~/.config/skymux/wifi-records/wifi-….json -- bash`.

| File | What | Licence |
|---|---|---|
| `plane-geo.jsonl` | 238 moments on flights with high satellites (Inmarsat, Panasonic, Intelsat, Viasat and one more), December 2023 to March 2025 | MIT, [From GEO to LEO](https://github.com/comnetsAD/From_GEO_to_LEO_IMC2025), IMC 2025 |
| `plane-leo.jsonl` | 17 stretches of up to 3.5 minutes on two Starlink flights, a packet every 10 ms, April 2025 | the same |
| `car-leo`, `wifi-mobile-train`, `car-mobile` | Starlink in a car, restaurant and office Wi-Fi, 4G, fast trains | CC BY-SA 4.0 and GPL 3.0, so they aren't kept here: `fetch.sh SOURCES OUT` makes them |

## A replay is not a flight

`measured` and `assumed` in each recording say what came from the flight. In short:

- **High satellites:** speeds, round trips, share of lost pings, and how long small downloads took are measured. How they change from second to second is not: speeds stay constant, and only the order of the round trips is made up.
- **Starlink planes:** round trips, losses and outages are measured every 10 ms. The download speed is what BBR reached at another moment of these flights, and the upload speed is assumed.
- **Queues** are assumed everywhere. Wi-Fi, mobile and train recordings hold speeds only: their round trips are assumed, and they have no loss.
- Who else was on board, and what their traffic did, is only in there as far as it slowed these measurements.

The planes' recordings are derived from its authors' work under [this licence](LICENSE-from-geo-to-leo).

`seen` holds how long downloads of an 89 KB file took on that flight. `check.py` repeats them over the replay.

## Format, `skymux.link-recording.v1`

One JSON object per line. Every list of values starts again when it runs out, so one value is a constant.

| Field | Meaning |
|---|---|
| `id`, `kind`, `network`, `source` | name, kind of connection, operator, where it comes from |
| `seconds`, `step_ms` | length, and time between two values |
| `down_mbps`, `up_mbps`, `rtt_ms` | speeds and round trip |
| `loss_down`, `loss_up` | share of packets lost, 0 to 1, outside of outages |
| `outages_down`, `outages_up` | `[start, length]` in ms: nothing arrives |
| `queue_ms` | what the queue in front of the link holds when full |
| `splits_tcp` | equipment on the plane answers TCP handshakes itself and carries the data its own way |
| `split_open_ms`, `split_extra_ms` | on such connections: what a new one takes beyond a round trip, and what a round trip takes beyond that of a ping |
