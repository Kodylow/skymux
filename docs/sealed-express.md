# Sealed Express (test version)

With normal [Express pages](how-it-works.md#express-pages), whoever runs the relay could read the pages. Sealed Express moves that work into an AWS Nitro Enclave: a locked part of a server that not even its owner can look into. Your device checks what runs inside before it sends an address.

**It has not run on real hardware yet.** The check is tested against a proof that a real enclave signed. Everything else was tested and timed with a stand-in, which protects nothing. It is off by default, and the phone apps cannot use it yet.

## How it works

1. The service makes a new TLS key each time it starts, and the key never leaves the enclave.
2. Your device connects to it through the relay, which passes on TLS that it cannot read.
3. Your device sends a random challenge. The enclave's hardware signs an answer that names the program by its hashes and the key by its certificate.
4. Your device checks that the signature leads to Amazon's root, that the answer is to its own challenge, that the certificate is the one on this connection, and that the program is on its list. If anything is wrong it sends nothing, and it never uses the readable Express instead.

This happens before you open a page, and one checked connection always waits. So a page needs one round trip, as normal Express does. [Measured results](benchmarks.md#sealed-express).

## What it protects

| Who | Can see | Cannot see |
| --- | --- | --- |
| The relay | That you use Express, when, and how much data | Addresses, pages, site names |
| The server around the enclave | The names of the sites that pages load from, when, and how much data | Which page, what is on it, or your address on the internet |
| Both together, if one operator runs them | Which sites you likely visited, by matching the times | Which page, or what is on it |
| The website | A visit from the server, without cookies | You |

So the operator learns about as much as from normal browsing through a relay. Hiding site names too would take a second, independent operator.

It does not protect against:

- **Amazon, or a flaw in its hardware.** The proof is only as good as the company that signs it. In 2025 researchers broke similar protection in Intel and AMD chips with physical access to the server ([TEE.fail](https://tee.fail/)).
- **A flaw or a back door in the program itself.** The proof says which program runs, not that it is good. That needs public code and a build that anyone can repeat to get the same hashes, and SkyMux does not have such a build yet.
- **Guessing from sizes.** The amount of data can hint at which page of a known site was opened.

It is not end-to-end encryption: the page is readable inside the enclave.

## Try it without the hardware

```bash
skymux-dev fake-sealed-express --trust-out trust.json
skymux relay --sealed-express 127.0.0.1:8445
skymux connect --relay http://127.0.0.1:8080 --http-listen 127.0.0.1:8081 --sealed-express trust.json
```

Then open `http://127.0.0.1:8081/`.

## What real hardware still needs

- An AWS account, and a server type that supports Nitro Enclaves.
- An enclave image that starts `skymux sealed-express`. `nitro-cli build-enclave` prints its hashes, `PCR0` to `PCR2`, which go into the trust file:

  ```json
  { "images": [{ "PCR0": "…", "PCR1": "…", "PCR2": "…" }] }
  ```

- A network bridge. An enclave has no network of its own, only a socket to its server, so a forwarder has to connect the two, such as [nitriding](https://github.com/brave/nitriding-daemon).
- A build that gives everyone the same hashes, and a safe way to get new hashes to devices with each release.
- Its own test of the browser that runs page scripts, which needs Linux 6.2 or later inside the enclave.
- A fair limit for each person. The service cannot tell people apart, so one of them can take all of its 32 pages at once.
