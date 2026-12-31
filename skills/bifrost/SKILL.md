---
name: bifrost
description: Make a port, a folder of static files or a single file of this machine public at an https address, for two days or less, with `bifrost open`. Use it to show someone a preview, a built site, a dev server, a dashboard or a report on another device, to open a local site on a phone, to receive a webhook, or whenever a task would call for cloudflared, ngrok, a Cloudflare tunnel or Tailscale Funnel.
---

# Bifrost

`bifrost open` gives a folder, a file or a service of this machine a public https address. It stops
working when its time is over or when `bifrost close` takes it down.

## Open a preview

1. Pick what to open.
   - Static files, like a built site or a report, need no server. Never start one for them. Open
     the folder that has the `index.html`, or the file itself: `bifrost open ./dist`. A new build
     shows on the next reload.
   - Anything else is a service on a port. Have bifrost run it, so that nobody has to stop it
     later: `bifrost open 3000 -- npm run dev`. See below.
   - A service that runs already is opened by its port alone: `bifrost open 3000`. It can keep
     listening on localhost.
2. Decide who should see it, see below. Then open the bridge:

   ```sh
   bifrost open ./dist --tailscale
   bifrost open 3000 --tailscale -- npm run dev
   ```

   The address is the only thing on stdout, so `url=$(bifrost open 3000)` works. The command
   returns at once and the bridge stays up without it.
3. Fetch the address yourself before you hand it over, a page and one of its assets. A 404 means
   that this machine is not among those the flags let in, which is likely with `--only`. Then
   `bifrost ls` shows whether the bridge is open, and `bifrost doctor` whether it works.
4. Give the person the address and until when it works. With `--password`, give them the
   `no typing` link, which leads straight in, and the password. Both are shown only once.

## A service that bifrost runs

`bifrost open 3000 -- COMMAND` starts the command in the current folder, with `PORT=3000` set, and
returns once port 3000 answers. It starts the command again whenever it ends, and stops it with
everything it started when the last bridge to the port closes or runs out of time.

- Options go before the `--`. The command isn't read by a shell, so wrap `&&` and the like:
  `-- sh -c 'npm run build && npm start'`.
- Many servers ignore `PORT`. Vite does, so name it: `-- npm run dev -- --port 3000`.
- The command has to stay in the foreground: `docker compose up -t 3` without `-d`, and no `&` at
  its end. Compose needs the `-t 3` to stop its containers in the ten seconds it has.
- It has a minute until the port answers. Install and build before, if that takes longer.
- If it doesn't start, the error has its last lines. Later output is in the file that `open` names.
- Never run it with `sudo`: bifrost can't stop what runs as another user.
- To restart it, kill it. To stop it, close the bridge. A server that you only kill comes back.
- The same command again gives the bridge new time and leaves the service that runs as it is. To run
  another command there, close the bridge first.

## Who may see it

The internet can open a bridge that has none of these flags. The name is hard to guess, but
whoever gets the link is in.

| flag | who gets in |
|---|---|
| `--tailscale` | devices of the tailnet |
| `--lan` | devices behind the same router as this machine |
| `--only 203.0.113.0/24` | that address or range, can be repeated |
| `--password` | whoever has the password, asked for on top of the rules above |

The first three add up. Whoever they keep out gets the 404 of a name that doesn't exist.

- For the person you work for, use `--tailscale` when their device is on the tailnet.
- For somebody else, use `--password`. Visitors type it on a page of bifrost's, or open the
  `no typing` link. Add a path to that link to lead to a certain page:
  `https://docs.example.com/.bifrost/PASSWORD/report.html`. It holds the password, so give it only
  to people who may have it. Scripts use `curl -u bifrost:PASSWORD`.
- Leave everything out only for what may be public, or for a webhook whose sender you can't name.
- Never open a database, an admin page or a debugger to everyone, nor a folder with files in it that
  aren't for them. Visitors get no list of a folder, but every file in it answers at its path. Names
  that start with a dot don't, except for `.well-known`.

## More

```sh
bifrost open 3000 --name docs --for 6h   # a name and a time of your choice
bifrost ls                               # the bridges of this machine
bifrost extend docs                      # start its time over
bifrost logs docs                        # follow its requests
bifrost close docs                       # take it down
bifrost doctor                           # find the step that fails
```

- Opening the same port or folder again gives the same address with new time. That also brings a
  bridge back after this machine restarted, along with its service if you give the command again.
- A bridge gets two days when you don't say, which is enough. `--for ever` keeps one open until
  it's closed. Use that only when the person you work for asks for a permanent bridge, never on
  your own judgment. The keeper may refuse it, and then its owner has to allow it.
- Close a bridge when the work is done, which also stops the service it runs. Don't close one you
  didn't open.
- A folder serves `/about` from `about.html`, and its `404.html` for what isn't there. An app with
  routes in the browser needs a copy of its `index.html` as `404.html`.
- The page sees plain http from localhost. Build absolute links from `X-Forwarded-Host` and
  `X-Forwarded-Proto`, or use relative ones. A page that calls an api on another local port needs
  a second bridge, or a dev server that proxies to it.
- A service that only answers to `localhost`, as Vite does, is noticed and gets that `Host`.
- Websockets and hot reload work.
- If something fails, run `bifrost doctor`. It names the step and what to do about it.
