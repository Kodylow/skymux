# Host your own relay

You need a Linux server with a public IP address, and ports 80 and 443 open to the internet. Run:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh
```

It ends with a pairing code. [Install SkyMux](https://skymux.replit.app) on your phone or Mac, then scan the square with the phone's camera. To type the code instead, choose **Get Boost** in the app, then **Use your own server**.

If the app can't reach the server, check that TCP ports 80 and 443 are open in your cloud provider's firewall, and that the relay runs: `sudo docker start skymux-relay`.

You don't need a domain name. If you have one that points to the server, add it at the end:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- relay.example.com
```

## Express pages

With Express, the relay loads a page on the ground and sends one small version of it. You choose it one page at a time, and the relay can read those pages. On a computer it also loads the text of up to 12 pages that each one links to, unless the reader turns that off, and it can read those too. It can read no others. A new relay offers it if the server has 1 GB of memory. To leave it out, add `--no-express`:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- --no-express
```

The memory is for a locked-in browser, which the relay runs for pages that are blank without scripts. It needs Linux 6.2 or later. On an older Linux, those pages open directly. Upgrades keep your choice. Add `--express` to turn it on later.

## Calls

The relay can also carry calls from Android phones, and repair the sound that a bad link loses. Open UDP port 8446 to the internet and add `--calls`:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- --calls
```

The relay can't listen in on call apps that encrypt between the people in the call, but its address is the one that others in the call see. Upgrades keep this on until you add `--no-calls`. App platforms such as Replit don't offer UDP, so this needs your own server. Read [what it helps and what it can't](../docs/calls.md).

## A second port

Some networks block port 443, or pass it through a proxy that breaks connections when it is busy. Open TCP port 8443 to the internet too and add `--second-port`:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- --second-port
```

Devices learn of it the next time they connect. From then on, one of their connections tries the second port, and the others follow if the usual one is blocked or keeps breaking. Upgrades keep this on until you add `--no-second-port`. [What this gains](../docs/benchmarks.md#a-second-port) is pages that load where port 443 is blocked or unusable, and little anywhere else.

## Several places

A relay far away makes pages slower: every trip goes through it, wherever the website is. If you use the internet in different parts of the world, or fly, put a relay in more than one place. Devices then use the nearest one, and change by themselves when another becomes nearer. For a website far from there, the relays work together: the one near you passes the connection to the one near the website, if that is faster.

You already have a relay and want to add one. On the server you have, run:

```bash
sudo docker exec skymux-relay add-location
```

It prints a command for the new server and a key that the command asks for. Whoever has the key controls your relays, so keep it private. Paired devices stay paired and learn of the new place the next time they connect.

- **Add a third** the same way, from any of them. The relays tell each other about the rest, up to eight others.
- **Remove one** in this order. Give up a server or its address only after these steps, because the others would keep looking for a relay at that address.
  1. On the server to remove, [remove the relay](#look-after-it) with its volume, which holds the key.
  2. On one of the others, run `sudo docker exec skymux-relay new-key`. It then works alone.
  3. Join each of the rest to that one again: run `add-location` there, and what it prints on each.

  Devices that were set up with the removed relay need a new pairing code. If someone else may have got into the removed server, unpair every device too.
- **Unpair every device** the same way, with `sudo docker exec skymux-relay new-key --unpair` in step 2. A relay that you haven't joined again keeps accepting the old devices.
- **Keep them on the same version.** Run the install command on each.
- **Websites may see another place.** What a far website sees is the address of the relay near it. It may show another language or ask you to confirm a sign-in.
- **Idle connections end when a device changes relay.** It waits until no page, download or call has been active for a few seconds.

[What this gains](../docs/benchmarks.md#several-relays) was measured on simulated links.

## Look after it

| To | Run |
| --- | --- |
| Pair another device | `skymux pair` |
| Add a server in another place | `sudo docker exec skymux-relay add-location` |
| Upgrade | The install command again. Paired devices stay paired, and if the new version doesn't come up, the old one is put back. |
| See what's wrong | `sudo docker logs skymux-relay` |
| Unpair every device | `sudo docker exec skymux-relay new-key --unpair`. With several relays, [join the others again](#several-places). |
| Remove it | `sudo docker rm -f skymux-relay && sudo docker volume rm skymux-relay && sudo rm -f /usr/local/bin/skymux` |

The relay's secret and its certificates are in the Docker volume `skymux-relay`. Keep that volume and you keep your pairings.

## Speed

Satellite links drop packets, and Linux's usual way of sending slows down sharply when that happens. BBR doesn't. The install command turns it on by loading the `tcp_bbr` module. To check that the relay has it:

```bash
sudo docker exec skymux-relay cat /proc/sys/net/ipv4/tcp_congestion_control
```

This should print `bbr`. If it doesn't:

- **On your own server or virtual machine,** run `echo tcp_bbr | sudo tee /etc/modules-load.d/skymux-relay.conf && sudo modprobe tcp_bbr`, then the install command again.
- **On a container-based server (LXC, OpenVZ),** only the provider can load the module. Ask them, or pick a provider that sells full virtual machines.
- **On an app platform,** the platform decides, and you can't change it. The relay still works.

## Other ways to run it

- **Docker Compose:** [compose.yaml](compose.yaml).
- **An app platform that provides HTTPS:** run the image with the command `relay`, and set `SKYMUX_AUTH_TOKEN` to a random secret of at least 32 characters. The relay listens on the platform's `PORT`.
- **Without Docker, using certificates instead of codes:** [skymux-relay.service](skymux-relay.service). Phones can't pair with this kind by code.
- **From source:** `sudo deploy/install.sh --build` in a copy of this repository.

## Share one laptop's connection

[share-from-laptop.sh](share-from-laptop.sh) lets a phone browse through SkyMux on your laptop with nothing installed on the phone.
