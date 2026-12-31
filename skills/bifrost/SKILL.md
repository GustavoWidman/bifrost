---
name: bifrost
description: Make a port of this machine public at an https address, for two days or less, with `bifrost open`. Use it to show someone a preview, a dev server, a dashboard or a report on another device, to open a local site on a phone, to receive a webhook, or whenever a task would call for cloudflared, ngrok, a Cloudflare tunnel or Tailscale Funnel.
---

# Bifrost

`bifrost open PORT` gives a service that runs on this machine a public https address. The service
can keep listening on localhost. The address stops working when its time is over or when
`bifrost close` takes it down.

## Open a preview

1. Start the service in the background, so that it outlives your command. Check that it answers:
   `curl -sI http://localhost:3000`.
2. Decide who should see it, see below. Then open the bridge:

   ```sh
   bifrost open 3000 --tailscale
   ```

   The address is the only thing on stdout, so `url=$(bifrost open 3000)` works. The command
   returns at once and the bridge stays up without it.
3. Fetch the address yourself before you hand it over, a page and one of its assets. A 404 means
   that this machine is not among those the flags let in, which is likely with `--only`. Then
   `bifrost ls` shows whether the bridge is open, and `bifrost doctor` whether it works.
4. Give the person the address and until when it works. With `--password`, give them the
   `no typing` link, which leads straight in, and the password. Both are shown only once.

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
- Never open a database, an admin page, a debugger or a file listing of a home folder to everyone.

## More

```sh
bifrost open 3000 --name docs --for 6h   # a name and a time of your choice
bifrost ls                               # the bridges of this machine
bifrost extend docs                      # start its time over
bifrost logs docs                        # follow its requests
bifrost close docs                       # take it down
bifrost doctor                           # find the step that fails
```

- Opening the same port again gives the same address with new time. That also brings a bridge back
  after this machine restarted.
- A bridge gets two days when you don't say, which is enough. `--for ever` keeps one open until
  it's closed. Use that only when the person you work for asks for a permanent bridge, never on
  your own judgment. The keeper may refuse it, and then its owner has to allow it.
- Close a bridge when the work is done. Don't close one you didn't open.
- The page sees plain http from localhost. Build absolute links from `X-Forwarded-Host` and
  `X-Forwarded-Proto`, or use relative ones. A page that calls an api on another local port needs
  a second bridge, or a dev server that proxies to it.
- A service that only answers to `localhost`, as Vite does, is noticed and gets that `Host`.
- Websockets and hot reload work.
- If something fails, run `bifrost doctor`. It names the step and what to do about it.
