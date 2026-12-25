# Coding on a plane

Turn SkyMux on with `skymux connect`. Then put `skymux run` in front of what you would type anyway:

```bash
skymux run npm install
skymux run pip install -r requirements.txt
skymux run ssh my-server
skymux run git pull
skymux run bash        # or your editor, or an AI coding tool: everything it starts goes through SkyMux
```

The command goes through SkyMux without changing the proxy settings of your computer. If SkyMux is off, it says so and runs the command as usual.

If you gave `skymux connect` another address with `--http-listen`, pass the same one: `skymux run --http-proxy 127.0.0.1:8090 npm install`.

## npm

To choose versions, npm downloads a list of every version that each package ever had. For a small project with Vite and React that was 49 MB of lists for 19 MB of packages.

With `skymux run`, the relay reads those lists on the ground, where that is quick, and tells SkyMux which versions npm will want. SkyMux then asks npm's registry for just those, over a connection that the relay can't read. npm still chooses the versions, checks the packages and writes `package-lock.json` as always.

This needs a relay that offers Express pages. The hosted server and relays from `deploy/install.sh` do.

**The relay learns the names of the packages you install, and the versions you accept.** Packages of a scope with its own registry, such as `@yourcompany/tool`, are never named. The relay can't change a package. At worst, it could leave out a new release of an older version line, so that npm picks one that is a little older.

npm runs as usual, with a line that says why, when a project uses workspaces or `overrides`, npm is set to another registry, a package is private, or an option isn't one that SkyMux knows.

## pip

pip asks for one thing at a time and waits for each answer. For `fastapi[standard]` it waits 177 times.

With `skymux run`, a small helper runs beside pip. It uses pip's own code to work out what pip will ask for next, and asks for many things at once. pip then finds them on your computer. pip still chooses the versions and checks every file. The relay learns nothing new: it sees `pypi.org` and `files.pythonhosted.org`, as with any website.

This needs pip 22.3 or newer. pip runs as usual, with a line that says why, when it is set to another index, or gets options such as `--platform` or `--no-binary`.

In `skymux run bash` and in AI coding tools, this covers `npm`, `pip`, `pip3` and `ssh`. It doesn't cover `python -m pip`, or the `pip` of a virtual environment that you activate inside. There, type `skymux run` in front again.

## A remote terminal

Over a satellite, each letter you type in `ssh` shows up after half a second or more. `skymux run ssh my-server` shows it at once, underlined, until the real one arrives. This also works for backspace, and inside `tmux`, `vim`, `nano` and Python on the other side. If the other side shows something else, the guess disappears.

It needs nothing on the server, and works whether SkyMux is on or off: `ssh` itself connects as usual, without the relay. The idea comes from [mosh](https://mosh.org), which also survives a change of network but has to be installed on the server and needs UDP.

- After Enter, the first letter waits for its echo, so that a password never shows.
- Letters that you insert in the middle of a line, the arrow keys, and programs that draw their own cursor wait as before.

## Other tools

`git`, `cargo`, `uv`, `yarn` and AI coding tools go through SkyMux like a browser does. In our measurements that changed little for `git` and `cargo`.

`git` with addresses such as `git@github.com:…` uses `ssh`, which goes around SkyMux. Use `https://` addresses instead.

[How much time this saves](benchmarks.md#installing-packages).
