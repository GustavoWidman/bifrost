# the keeper

the keeper is `bifrost serve`. one of them runs per tailnet, on a machine that also has a public address. it holds the bridges, decides who may open one, and runs an upstreamer of its own that carries the requests.

## without nix

you need the `bifrost` and [`upstreamer`](https://github.com/GustavoWidman/upstreamer) binaries on the server, and `bifrost` on every machine that opens bridges.

```bash
bifrost serve \
  --zone preview.example.com \
  --listen 100.64.0.1:45733 \
  --allow tag:fleet \
  --allow you@example.com
```

`--listen` is the server's tailnet address. the keeper stays in the foreground, so give it to systemd or whatever keeps your services up. it stops when its upstreamer stops or takes no more changes, and expects to be started again.

restart the keeper after you replace the upstreamer binary. a mac has one more rule: a keeper that was killed by force leaves its upstreamer behind, and the next one won't start until you stop that too.

on the other machines, `~/.config/bifrost/config.toml` or `/etc/bifrost/config.toml` says where the keeper is:

```toml
url = "http://100.64.0.1:45733"

# the ports relays listen on, one per open bridge. this is the default
relay-ports = "45740-45839"
```

`$BIFROST_URL` wins over both files. if a machine has a firewall on its tailnet interface, open those ports there. the nix module does.

## the proxy in front

bifrost doesn't do certificates. a proxy you already run holds port 443, terminates tls for `*.preview.example.com` and hands the requests to `127.0.0.1:45734` as plain http. the certificate has to be a wildcard one, which let's encrypt only gives out over a dns challenge.

the proxy has to do three things:

- keep the `Host` header.
- put the visitor's address in `X-Real-IP`, and replace one that a visitor sent. the access rules, the rate limits and `bifrost logs` go by it. if a visitor can choose that header, they can choose who they are. for the same reason the keeper takes requests from its own machine alone, so this proxy has to run next to it, and any program on that machine can get past the rules.
- pass websockets through.

upstreamer does all three without being told. in nginx it looks like this:

```nginx
map $http_upgrade $connection_upgrade {
  default upgrade;
  ''      "";
}

server {
  listen 443 ssl;
  server_name *.preview.example.com;
  ssl_certificate     /etc/ssl/preview/fullchain.pem;
  ssl_certificate_key /etc/ssl/preview/key.pem;

  location / {
    proxy_pass http://127.0.0.1:45734;
    proxy_http_version 1.1;
    proxy_buffering off;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $connection_upgrade;
  }
}
```

point the dns record straight at the server. behind a cdn, the visitor's address is the cdn's unless your proxy knows better, and `--lan` and `--only` stop making sense.

## the domain for `--tailscale`

a device of your tailnet that opens `docs.preview.example.com` looks the name up, gets the server's public address, and arrives over the internet with its router's address. nothing about that request says tailnet.

so the keeper takes a second domain, whose wildcard record leads to the server's tailnet address:

```text
*.preview.example.com        A  203.0.113.7    the public address
*.tail.preview.example.com   A  100.64.0.1     the tailnet address
```

```nix
services.bifrostd.tailnetZone = "tail.preview.example.com";
```

the proxy needs a certificate for it and hands it to the same port. a request that comes that way carries the device's tailnet address, and that's what the rule looks at. from outside the tailnet, those addresses lead nowhere.

every bridge answers under both domains, and `open` prints the one that works for the people you let in.

the second domain may sit under the first one, as it does here. then nobody can call a bridge `tail`.

if your tailnet has a dns server of its own that already sends `*.preview.example.com` to the tailnet address, set `tailnetZone` to the same domain as `zone`.

## changing who gets in

opening a port again with other flags changes who gets in, and with none it leaves that alone. a new rule or a new password counts from the next request on. a websocket that's already open stays open, so close the bridge and open it again if somebody has to go right away.

the password is asked for by the keeper. its upstreamer sends it every request to such a bridge first, over loopback, with [forward auth](https://github.com/GustavoWidman/upstreamer/blob/main/docs/config.md#forward-auth). if there's no answer, nobody gets in.

bridges with a password keep `/.bifrost` for the login. your service never sees a request for that path or anything below it.

## how long a bridge may stay

`--max`, or `services.bifrostd.maxLease`, is the longest lease the keeper gives out. it starts at `48h`, and takes lengths like `12h` or `7d`. a bridge that was opened without a time gets two days, or the maximum if that's shorter.

`ever` takes the maximum away. then `bifrost open 3000 --for ever` and `bifrost extend docs --for ever` leave a bridge open until somebody closes it, through restarts of the keeper too. nobody has to ask you first, so only set it if the machines you let in may do that.

opened or extended again without a time, a bridge never ends earlier than it would have, so one without an end keeps going without one. ask for a time to give it an end.

a lower maximum counts for what is asked from then on. bridges that are open keep the end they have.

## who may open bridges

the keeper asks tailscale on its own machine who is behind each connection, and compares the answer with `--allow`. an entry is a tag (`tag:fleet`) or a login (`you@example.com`). a machine with a tag has no login, so it's let in by its tag or not at all.

whoever is let in sees every bridge and what it leads to, a port or the path of a folder, and may extend or close it. a machine opens only what's its own, because the keeper takes the address from the connection and never from the request.

a web page can't use your browser to open a bridge. the keeper takes nothing but json, sends no cors headers, and answers only to an ip address or a full name under `.ts.net` as its host.

## what it keeps

| where | what |
| --- | --- |
| `/var/lib/bifrostd/bridges.json` | the bridges, with password hashes and never a password |
| `/run/bifrostd/upstreamer.json` | the config it renders for its upstreamer |
| `/run/bifrostd/access.log` | the requests, cut at 16 MiB. `bifrost logs` reads it |

a link with the password in its path ends up in that log, and in the one of the proxy in front if it keeps one. `bifrost logs` leaves those lines out.

if `bridges.json` can't be read, the keeper refuses to start and leaves the file as it is.

## how long a relay lives

a relay outlives the command, the shell and the terminal that started it. it doesn't outlive a systemd unit: if your agent runs inside of one and that unit stops, systemd takes the relay with it. the bridge then answers that it's out, until the port is opened again.

a relay that runs a service has a second process beside it, `bifrost watcher`. it does nothing until the relay is gone, and then stops the service if the relay couldn't. it ignores a polite `pkill bifrost`. `pkill -9 bifrost` takes both at once, and then the service stays.

the command of a service never leaves the machine. the keeper only knows the port.

## keeping an eye on it

`http://100.64.0.1:45733/healthz` answers `ok` on the tailnet while the keeper runs. `https://bifrost.preview.example.com` answers 200 from the outside, through the proxy, the certificate and the keeper's own upstreamer, so it's the one to put in your monitoring. no bridge can take that name.
