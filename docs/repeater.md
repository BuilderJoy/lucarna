# Host your own Lucarna repeater

The repeater lets two computers behind different routers meet with only a 9-digit code and a PIN. Both
connect out to it, so neither opens a port. It forwards end-to-end encrypted bytes and cannot read the
screen, the keyboard, the files or the PIN. Whoever runs it can see the IP addresses, the session codes,
the times and the amount of traffic.

Lucarna has no public repeater yet, so each computer must be told which one to use.

## What you need

- A Linux server with a public IP address, Docker and TCP port 443 free.
- Optional: a domain name you own, pointing at the server. An IP address works too.

Bandwidth is the main cost: every byte of a session enters and leaves the server.

## Start it

From a copy of the Lucarna repository on the server:

```bash
docker compose -f packaging/repeater/docker-compose.yml up -d --build
docker logs lucarna-repeater
```

The log must say `lucarna-repeater listening on 0.0.0.0:4443`. The container listens on 4443 and Docker
publishes it as 443. Allow TCP 443 in the firewall of the server and of the hosting provider.

Building needs several GB of disk and memory. On a small server, build the image elsewhere and copy it.

## Use it

Set `LUCARNA_REPEATER` on **both** computers and start Lucarna from the same terminal:

```bash
LUCARNA_REPEATER=repeater.example.com:443 lucarna            # Linux
LUCARNA_REPEATER=repeater.example.com:443 /Applications/Lucarna.app/Contents/MacOS/lucarna
```

```powershell
$env:LUCARNA_REPEATER = "repeater.example.com:443"; & "C:\path\to\lucarna.exe"
```

Press **Start sharing**. The page says *Reachable from the internet with the code* when the repeater has
the code, or the reason when it does not.

To check a repeater without a second computer, from the repository:

```bash
LUCARNA_REPEATER=repeater.example.com:443 cargo test -- --ignored live_own_repeater
```

## Limits

Change them in the `command` list of `docker-compose.yml`.

| Option | Default | Meaning |
|---|---|---|
| `--max-sessions` | 500 | Sessions at the same time |
| `--max-waiting` | 2000 | Computers waiting for a viewer |
| `--max-per-ip` | 16 | Connections from one IP address |
| `--rate-limit` | 20 | Wrong codes per IP address and minute |
| `--wait-ttl` | 900 | Seconds a computer may wait before it registers again |
| `--stats-interval` | 0 (300 in the Docker recipe) | Seconds between lines of totals in the log; 0 is off |

A session with no traffic either way for 15 minutes is closed.

## Good to know

- **The repeater must see real client addresses.** Behind a TCP proxy or load balancer, and on Docker
  Desktop, every client seems to come from one address: they share the 16 connections and the wrong-code
  limit. Run it directly on a Linux server.
- **It is not TLS.** It uses port 443 because most networks allow it, but a firewall that inspects traffic
  can block it, and an HTTP proxy (nginx in `http` mode, Cloudflare's normal proxy) cannot carry it.
- **Logs** hold only totals: no IP addresses and no codes.
- **Restarting it** ends the sessions in progress. Waiting computers register again by themselves.
