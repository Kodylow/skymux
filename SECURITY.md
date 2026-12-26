# Security policy

SkyMux carries people's traffic over networks they don't control, so reports are very welcome.

## Report a vulnerability

Use GitHub's private reporting: [open a private report](https://github.com/Kodylow/skymux/security/advisories/new).
Only the maintainer and the people they invite can see it.

Please don't use a public issue, pull request or discussion. If the link doesn't work for you, open
an issue that says only that you need a private channel, with no details.

Helpful things to include: the version (`skymux --version`) or commit, which part is affected, steps
to reproduce it, and what an attacker could do. Test only against a relay you run yourself. Leave out
real relay tokens, pairing codes and private keys.

## Supported versions

Fixes go into the latest release. Older versions don't get separate fixes.

## What counts

Examples of what we want to hear about:

- Reading or changing someone's traffic, or weakening website encryption.
- Using a relay without its token or certificate, or guessing a pairing code.
- Making a relay reach private, loopback or cloud metadata addresses.
- Reaching the local proxy or control page from another device or from a website.
- Leaking tokens, keys or browsing destinations through logs, reports or storage.
- Getting paid relay access without paying, or using someone else's account.

These are known limits rather than vulnerabilities:

- A relay operator can see which hosts and ports you connect to, though not the contents of HTTPS.
- On a computer, sites that are closer to you than the relay are opened directly by default. They see your own address, others may see it when the client tests how near they are, and the network you are on can see which sites you open. `--always-relay`, or **Use Boost for nearby sites too** in the Mac app, turns that off. On phones that setting is on by default.
- While the relay can't be reached, the phone and Mac apps open sites directly, whatever that setting says, so sites see your own address. `skymux connect` does so only with `--direct-when-down`.
- Someone who already controls your unlocked device can read what SkyMux stores there.

[threat_model.md](threat_model.md) has the full picture.
