# TJ relay

Connects phones to the computers running TJ. It runs on a machine that is always on, behind a reverse proxy that only lets in devices with a client certificate. Each computer dials out to it, so a laptop stays reachable from whatever network it's on.

```
Phone ── certificate ──▶ proxy ──▶ tj-relay ◀── proxy ◀── certificate ── computer
```

- **It can't read your sessions.** Requests and replies are encrypted between the phone and the computer, with a secret that only the pairing QR code carries.
- **What it does see:** which computers are connected, when and how much is sent, and for each thread that wants you, a random ID and a kind such as "approval". It keeps that in memory and writes nothing to disk.
- **Names come from certificates.** A computer is called what its certificate's subject says (`CN=laptop`), in lowercase letters, digits and hyphens. So no device can pose as another.

## Set it up with Caddy

Nothing but the proxy may reach the relay's port, because it believes the certificate name the proxy passes on. Don't publish the port. Add the relay to the compose file Caddy is in, so they share a network:

```yaml
  tj-relay:
    build: ../tj-relay
    container_name: tj-relay
    restart: always
    init: true
    read_only: true
    cap_drop: [ALL]
```

`build` points to a copy of this folder. Then add the site from [Caddyfile](Caddyfile) under your own name. `devices_only` there is the snippet that requires a certificate:

```
(devices_only) {
	tls {
		client_auth {
			mode require_and_verify
			trust_pool file {
				pem_file /etc/caddy/ca.pem
			}
		}
	}
}
```

Then point each computer at it with `tj relay tj.example.com laptop.pem`, and pair phones as described in [ANDROID.md](../ANDROID.md).

`TJ_RELAY_LISTEN` changes the address it listens on, `0.0.0.0:8080` by default.

## Limits

It can't wake a sleeping computer. Phones see it as offline, and nothing is queued for it.
