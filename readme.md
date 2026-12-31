<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/observatory-dark.webp">
  <img src="docs/img/observatory-light.webp" width="880" alt="a golden observatory drawn in characters. its barrel throws a beam of six colours into the sky">
</picture>

# bifrost

one command makes a local port public. for a while.

[![release](https://img.shields.io/github/v/release/GustavoWidman/bifrost?label=release&color=b8862f)](https://github.com/GustavoWidman/bifrost/releases)
[![runs on linux and macos](https://img.shields.io/badge/runs_on-linux_%7C_macos-5d6675)](#setting-it-up)
[![license: mit](https://img.shields.io/badge/license-mit-5d6675)](LICENSE)

</div>

something runs on a port of your machine, and somebody else has to see it:

```console
$ bifrost open 3000
https://quiet-otter-x7k2.preview.example.com
open until mon 28 dec, 23:40. `bifrost close quiet-otter-x7k2` takes it down.
```

that address works from anywhere, with a real certificate, until you close it or two days pass. the port can stay on localhost and the firewall can stay shut.

it does the job of a cloudflare tunnel or tailscale funnel with parts you already run: a tailnet, a server with a public address, and your own domain. nobody else gets to read the traffic.

```mermaid
flowchart LR
  a["<b>a browser</b><br>anywhere"] -- https --> b["<b>your proxy</b><br>holds the wildcard<br>certificate"]
  b --> c["<b>the keeper</b><br>knows which name<br>leads where"]
  c -- tailnet --> d["<b>a relay</b><br>on the machine that<br>opened the bridge"]
  d --> e["<b>localhost:3000</b><br>or a folder"]
```

named after the bridge between the worlds, which heimdall opens for people he knows and shuts behind them. this one mostly carries vite.

## why

my coding agents build pages on machines that have no screen, and i want to look at them on my phone. every way to do that wanted something from me. funnel has three ports and one name per machine. cloudflare's quick tunnels give up on server-sent events, and cloudflare reads whatever passes. a line in my proxy's config works fine, until i find it there a year later.

so a bridge is a lease. nobody has to remember to clean up, because it ends by itself.

## opening a bridge

```bash
# port 3000, under a random name, for two days
bifrost open 3000

# a folder or a file, with no web server around it
bifrost open ./dist

# a server that bifrost starts, and stops with the bridge
bifrost open 3000 -- npm run dev

# a name and a time of your choice
bifrost open 3000 --name docs --for 6h

# what's open on this machine, or on all of them
bifrost ls
bifrost ls --all

# start its time over, watch who comes by, take it down
bifrost extend docs
bifrost logs docs
bifrost close docs

# it doesn't work and you want to know which part
bifrost doctor
```

the address is all that `open` writes to stdout, so `url=$(bifrost open 3000)` does what you hope. `ls` looks like this:

```text
NAME              TO           LEFT   WHO                URL
docs              ~/docs/dist  5h52m  tailnet, password  https://docs.tail.preview.example.com
quiet-otter-x7k2  5173         47h    anyone             https://quiet-otter-x7k2.preview.example.com
```

open the same port again and you get the same address with new time. that's also how you bring a bridge back after a reboot.

two days is what a bridge gets when you don't say, and the most the keeper gives out. its owner can change the second part. with `maxLease = "ever"` there, this one stays until you close it:

```bash
bifrost open 3000 --for ever
```

that's the one kind you have to remember. `bifrost ls` helps.

some dev servers only talk to `localhost` and turn every other name away. bifrost asks yours before it opens, and if it's one of those, it gets the `Host` it wants. websockets work, so hot reload does too.

### a folder is enough

a built site is files in a folder, and those need no web server:

```bash
bifrost open ./dist
bifrost open report.html
```

bifrost answers for them by itself, so there's no port to pick and no process to stop later. it looks at the disk on every request, and a new build shows on the next reload.

`/about` finds `about.html`, and a page that isn't there gets your `404.html`. names that start with a dot stay private, except for `.well-known`, and so do links that lead out of the folder. nobody gets a list of what's in it. bifrost won't open your whole home folder, however nicely you ask.

### let it run the server

a dev server that was started for a bridge is still there when the bridge is gone, and nobody remembers why. so have bifrost start it:

```console
$ bifrost open 3000 -- npm run dev
https://quiet-otter-x7k2.preview.example.com
open until mon 28 dec, 23:40. `bifrost close quiet-otter-x7k2` takes it down.
the service runs until then, and is started again if it ends. its output is in /home/you/.local/state/bifrost/3000.log
```

it runs in the folder you're in, with `PORT=3000` set, and has a minute until port 3000 answers. if it doesn't, you get the last lines it said and no address.

when the server dies, visitors read that the bridge is out, and bifrost starts it again after a second. the pause doubles with every death, up to a minute, and is short again once the server has lasted one. that also makes a restart easy. you kill it, bifrost does the rest.

when the bridge ends, for whatever reason, the server gets a `SIGTERM` along with everything it started. ten seconds later comes the `SIGKILL`. `bifrost close` waits for that, and the port is free when it returns. if you opened the port under a second name, the server stays until that bridge ends too.

the command has to stay in the foreground, so it's `docker compose up` without the `-d`. add `-t 3` to that, as compose gives each container ten seconds to stop and bifrost has no more than that for all of them. a program that detaches itself is gone from bifrost's sight, and stays. so does one that runs as somebody else, like with `sudo`, because bifrost may not stop it.

## who gets in

without any flag, everyone who has the link. the names are hard to guess and search engines are told to stay out, but a link travels.

```bash
# devices of your tailnet
bifrost open 3000 --tailscale

# devices behind the same router as this machine
bifrost open 3000 --lan

# an address or a range, as often as you like
bifrost open 3000 --only 203.0.113.0/24

# whoever knows the password. bifrost makes one up and shows it once
bifrost open 3000 --password
```

the first three add up, so `--tailscale --lan` lets both in. a password comes on top of them.

everybody they keep out gets a 404. it's the same 404 as for a name that never existed, byte for byte, so it doesn't even say that there's something to be kept out of.

`--lan` goes by the public address tailscale sees your machine behind. if your router gets a new one, the rule follows within seconds.

`--tailscale` prints an address under a second domain that leads to your server's tailnet address. it has to, because a phone that opens the public one comes in from the internet like everyone else, tailnet or not.

### the password

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/login-dark.webp">
  <img src="docs/img/login-light.webp" alt="the login page twice. on the left a ring of six colours lies over the words who goes there, this bridge has a password, and a field with a button that says cross. on the right a beam has come down on the ring">
</picture>

```console
$ bifrost open 3000 --name docs --password
https://docs.preview.example.com
password k7Hq-wP2m-xR9d, shown only now
no typing: https://docs.preview.example.com/.bifrost/k7Hq-wP2m-xR9d
open until mon 28 dec, 23:40. `bifrost close docs` takes it down.
```

whoever opens the address types the password once, and the beam takes them to the page they asked for. the browser keeps it in a cookie that no other bridge can read.

the last link skips all that and goes straight in, which is the one you want on a phone. put a path behind it to land on a certain page, like `/.bifrost/k7Hq-wP2m-xR9d/report.html`. the password is in there, so send it like you'd send a password.

scripts use basic auth, with any user name: `curl -u bifrost:k7Hq-wP2m-xR9d https://docs.preview.example.com`. every other `Authorization` header goes to your service untouched.

## for agents

the package carries a skill, `share/bifrost/skills/bifrost`, that teaches a coding agent when to open a bridge, whom to let in and to close it afterwards. link it where your agent looks for skills:

```nix
home.file.".claude/skills/bifrost".source = "${bifrost}/share/bifrost/skills/bifrost";
```

it's plain markdown, and [you can read it too](skills/bifrost/SKILL.md).

## setting it up

you need a tailnet, a machine with a public address on it, and a wildcard dns record and certificate for the domain the bridges live under.

add the flake:

```nix
inputs.bifrost.url = "github:GustavoWidman/bifrost/stable";
```

the machine with the public address runs the keeper:

```nix
imports = [ bifrost.nixosModules.default ];

services.bifrostd = {
  enable = true;
  zone = "preview.example.com";
  # its own tailnet address
  address = "100.64.0.1";
  # who may open bridges: tailscale tags, or people
  allow = [ "tag:fleet" "you@example.com" ];
};
```

the proxy that already holds port 443 there gets one more site, which hands `*.preview.example.com` to `127.0.0.1:45734`. with [upstreamer](https://github.com/GustavoWidman/upstreamer), that's:

```nix
services.upstreamer.virtualHosts."*.preview.example.com" = {
  tls.acmeCert = "preview.example.com";
  proxy.to = "http://127.0.0.1:45734";
};
```

every machine that opens bridges, that one included, gets the command:

```nix
imports = [ bifrost.nixosModules.default ]; # or darwinModules on a mac

programs.bifrost = {
  enable = true;
  url = "http://100.64.0.1:45733";
};
```

then `bifrost doctor` checks each step between the internet and the machine you run it on, and says what to do about the one that's missing.

[docs/keeper.md](docs/keeper.md) has the rest: other proxies, running it without nix, the domain for `--tailscale`, and what the keeper keeps.

## how it works

`bifrost open` starts a small process, the relay, and lets go of it. the relay listens on the machine's tailnet address, on a port from 45740 to 45839, takes connections from the keeper alone, and passes the bytes on to localhost or answers with your files. it tells the keeper every five seconds that it's still there, and it exits when its bridge ends.

the keeper asks tailscale who is calling, so there are no accounts and no tokens. it writes its bridges down as the routes of an upstreamer it runs itself, next to the proxy you already have. opening a bridge never touches your proxy's config, and the worst thing bifrost can break is bifrost.

when a relay goes quiet, visitors read that the bridge is out. when it's back, so is the bridge.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/pages-dark.webp">
  <img src="docs/img/pages-light.webp" alt="three pages of bifrost, each a drawing over one line. a beam lands on a ring: the bridge stands. a burnt ring alone: no bridge here, it closed, or it never was. a beam that breaks off above the ring: the bridge is out, the machine on the other side stopped answering, try again in a moment">
</picture>

## sharp edges

- **a public bridge is public.** it's your dev server, with its stack traces and its debug toolbar, on the internet. use `--tailscale` or `--password` unless you mean it.
- **bridges share a domain with each other.** `docs.preview.example.com` can set cookies for all of `preview.example.com`, and for `example.com` above it. if your real sites trust cookies from anywhere under your domain, give bridges a domain of their own.
- **whoever may open bridges may close all of them.** the keeper lets a machine in or it doesn't. it's for one person's machines, or for people who'd lend each other a laptop.
- **the service has to speak plain http.** a dev server that insists on its own https won't get along with the relay's end of the line.
- **`--lan` means the router's public address.** some providers put many homes behind one of those. then your lan is bigger than you think, and `--password` helps.
- **your service gets the password too.** it's in the cookie that comes with every request. it opens nothing but that one bridge, though maybe don't log your headers.
- **a page on one bridge can't simply call another that has a password.** browsers leave the cookie out of such requests. if your frontend and its api are on two bridges, use one of the other flags for the api.
- **a folder has no routes.** an app that draws its pages in the browser gets a 404 when somebody reloads one in the middle. copy `index.html` to `404.html`, and the app is what they get.
- **a reboot ends the relay.** the server it ran goes too. the bridge stays in the list, but it leads nowhere until you open it again, the same way as before.

## releases

`stable` is a branch that moves to each release once its builds are in the cache. follow it, add the cache, and none of your machines has to compile bifrost:

```nix
nix.settings = {
  substituters = [ "https://cache.r3dlust.com" ];
  trusted-public-keys = [
    "cache.r3dlust.com-1:Wdkf9mes2ued0P7C7CL3Jax1b4KPuJwQpM3h4G/Z+yI="
  ];
};
```

it has builds for x86_64-linux, aarch64-linux and aarch64-darwin. leave bifrost's `nixpkgs` alone (no `inputs.nixpkgs.follows`), or you get a different build that nobody has cached.

## hacking on it

```bash
nix develop        # the toolchain, and the upstreamer the tests run
cargo test         # a real keeper, a real upstreamer and a fake tailscaled, on loopback
nix flake check    # the tests, clippy and the package, plus a vm test on linux
```

the vm test has three machines: a server with the keeper, a laptop with its firewall up, and a visitor who tries the doors.

---

close your bridges behind you. or don't, most of them do it themselves.
