# Sealed Express on AWS

Builds and tries the image that an AWS Nitro Enclave runs for [sealed Express](../../docs/sealed-express.md). It has started in a simulated enclave, but never in a real one.

## Try it on real hardware

You need an AWS account. The trial costs about **$0.33** for its full two hours, and then the server shuts down and deletes itself.

1. Download [trial.yaml](trial.yaml).
2. Open [Create stack](https://us-east-1.console.aws.amazon.com/cloudformation/home?region=us-east-1#/stacks/create) in the AWS console. Choose **Upload a template file** and pick `trial.yaml`.
3. Name the stack `skymux-trial`. For **Commit**, paste the full id of the newest [commit](https://github.com/Kodylow/skymux/commits/main).
4. Choose **Next** until you can choose **Submit**.
5. Wait until the stack says `CREATE_COMPLETE`, which can take up to an hour. The result is on its **Outputs** tab.
6. Choose **Delete** to remove everything, and check that the stack disappears. If you forget, the server shuts itself down after two hours, and what stays costs nothing. A server that hangs can't do that and goes on costing money, so check that none is left under [Instances](https://us-east-1.console.aws.amazon.com/ec2/home?region=us-east-1#Instances:).

The server builds the image from the public source, starts it, and loads five public pages through it, as a device would. It has no way in from the internet, no login key and no rights in your account.

### What it costs

Prices for US East (N. Virginia) on 23 December 2026, from [AWS's price list](https://aws.amazon.com/ec2/pricing/on-demand/):

| | Per hour | Two hours | A month, if you kept one |
| --- | ---: | ---: | ---: |
| Server, `c6a.xlarge` | $0.153 | $0.306 | $111.69 |
| Public address | $0.005 | $0.010 | $3.65 |
| 40 GB disk | $0.004 | $0.009 | $3.20 |
| **Total** | **$0.162** | **$0.325** | **$118.54** |

Enclaves cost nothing extra. Data that leaves AWS costs $0.09 per GB after the free allowance; the trial sends almost none. Taxes are not included. An Intel or AMD server needs four processors, because the enclave takes two whole ones.

## Build the image

With [Nix](https://nixos.org/download/) on an Intel or AMD computer with Linux:

```bash
nix build github:Kodylow/skymux#sealed-express-image
```

`result/` then holds the image, and `trust.json` with its hashes, for `skymux connect --sealed-express`. The same commit gives everyone the same hashes, so you can check that a hash you were given stands for the public source. One part is not built from source: the page browser is a ready-made Chromium that [Playwright](https://playwright.dev/) distributes, and the build only checks that it is that exact file. GitHub builds the image [on its own computers](../../.github/workflows/sealed-image.yml) when a file in this directory that shapes it changes, and shows the hashes.

## Let devices use it

Every version of SkyMux brings [a list of images](../../crates/skymux-net/src/sealed_images.json) that it believes. A relay started with `--sealed-express` says so when a device connects, and a device with a list then loads Express pages only that way. The list comes with the signed app and never from a relay, which could otherwise name a program of its own. It is empty until an image has run on real hardware, and then devices ignore the offer.

To add an image:

1. Merge the change that the image should contain, and note that commit.
2. Build the image from that commit, and add its `commit`, `PCR0`, `PCR1` and `PCR2` to the list in a second change. The list can't be in the image's own commit, because it is part of the program and would change the hashes.
3. GitHub builds the image again. It refuses hashes that differ, and commits that are not on `main` yet. `scripts/check-sealed-images.sh` does the same on your computer.
4. Release that version. Start the new image only when most devices have it, and until then keep running the old one: a device that doesn't know an image loads no Express pages from it.
5. Remove the old image from the list once no relay runs it. If an image turns out to be unsafe, remove it at once. Devices go on believing it until they update.

| File | What it does |
| --- | --- |
| [image.nix](image.nix) | Puts SkyMux, the page browser and Linux together |
| [kernel.nix](kernel.nix), [kernel.config](kernel.config) | Linux with what the page browser's jail needs, and without what an enclave never uses |
| [sealed-image.yml](../../.github/workflows/sealed-image.yml) | Repeats the build on GitHub |
| [trial.yaml](trial.yaml), [trial.sh](trial.sh) | The trial above |

## Run it yourself

On a server started with enclaves turned on, with Amazon's `nitro-cli` installed and at least 4096 MB set aside in `/etc/nitro_enclaves/allocator.yaml`:

```bash
nitro-cli run-enclave --eif-path sealed-express.eif --enclave-cid 16 --memory 4096 --cpu-count 2
skymux sealed-bridge --enclave 16
skymux relay --sealed-express 127.0.0.1:8445
```

The bridge connects the enclave to the internet and can't read what it carries. It lets the enclave reach only public addresses on port 443. Anyone who reaches the bridge's own address can load pages, so keep it on `127.0.0.1` or allow only your relay.
