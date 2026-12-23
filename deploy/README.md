# Host your own relay

You need a Linux server with a public IP address, and ports 80 and 443 open to the internet. Run:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh
```

It ends with a pairing code. Scan the square with your phone, or type the code into SkyMux.

You don't need a domain name. If you have one that points to the server, add it at the end:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- relay.example.com
```

## Express pages

With Express, the relay loads a page on the ground and sends one small version of it. You choose it one page at a time, and the relay can read those pages and no others. To turn it on, add `--express`:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- --express
```

The server needs 1 GB of memory and Linux 6.2 or later, because the relay runs a locked-in browser for pages that are blank without scripts. On an older Linux, those pages open directly. Upgrades keep Express on until you add `--no-express`.

## Calls

The relay can also carry calls from Android phones, and repair the sound that a bad link loses. Open UDP port 8446 to the internet and add `--calls`:

```bash
curl -fsSL https://raw.githubusercontent.com/Kodylow/skymux/main/deploy/install.sh | sudo sh -s -- --calls
```

The relay can't listen in on call apps that encrypt between the people in the call, but its address is the one that others in the call see. Upgrades keep this on until you add `--no-calls`. App platforms such as Replit don't offer UDP, so this needs your own server. Read [what it helps and what it can't](../docs/calls.md).

## Look after it

| To | Run |
| --- | --- |
| Pair another device | `sudo docker exec skymux-relay pair` |
| Upgrade | The install command again. Paired devices stay paired, and if the new version doesn't come up, the old one is put back. |
| See what's wrong | `sudo docker logs skymux-relay` |
| Unpair every device | `sudo docker exec skymux-relay rm /data/token && sudo docker restart skymux-relay` |
| Remove it | `sudo docker rm -f skymux-relay && sudo docker volume rm skymux-relay` |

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
