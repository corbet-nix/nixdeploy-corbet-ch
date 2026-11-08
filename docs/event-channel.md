# The event channel (optional)

`nixdeploy notify` and `nixdeploy watch` are a **doorbell**, not a second delivery path.
They exist to remove one cost — every receiver asking "anything new?" on a timer — without
changing who decides what a machine runs.

```
publication (the release service)
  └─ writes channels/stable.json                    (signed, unchanged)
       │
       │  local stat/read, no network
       ▼
nixdeploy notify  (one per site, read-only, holds no key)
  └─ GET /events  ── Server-Sent Events ──►  nixdeploy watch  (one per receiver)
                                               └─ on event: `receive` pipeline
                                                  (fetch + verify the pointer itself)
```

## What the event is, and is not

The event is the current **signed envelope** (the same bytes `stable.json` holds), sent:

- once when a subscriber connects, so a reconnecting machine immediately learns the head;
- once per change of the file;
- `: keepalive` every `--heartbeat` seconds of silence, so a silently dead TCP connection is
  detectable.

It is **not** authority. Nothing in `watch` trusts the body: the run it triggers calls the
ordinary `receive` pipeline, which fetches the pointer from `receiver.manifest.url` and
verifies the release key exactly as a timer tick did. A compromised notifier can withhold an
event, or replay an old signed one — the same two things anyone who can serve the pointer can
already do — but it cannot make a machine run an unsigned closure. The notifier process holds
no key, no writable state and no credentials.

## Why SSE and not a broker

The receiver is deliberately synchronous (one blocking `ureq` client, no async runtime). SSE
is a chunked HTTP response the same client reads line by line, so the client side is a reader
loop plus reconnect, not a runtime and a dependency. NATS and MQTT would both work as
transports; each adds a broker to operate, credentials and TLS to manage, and a new client
runtime to a crate that has none — for a fan-out this small. The `reconnect → read the head
once` semantics are the ones a durable consumer gives you, without the broker.

## No timer, no poll

With `receiver.notify.url` set, the scheduled timer is not installed at all. There is no
steady-state request: a machine holds one idle connection and sends nothing. A connection that
cannot be established, or that ends, is followed by:

1. one ordinary `receive` run (the pull floor — it fetches and verifies the head);
2. an exponential backoff of 1 s, 2 s, 4 s … capped at 60 s, then a reconnect.

So a notifier that is down degrades convergence to "at the backoff ceiling", never to "this
machine cannot converge". The same read happens after a *clean* end of stream, because a head
may have moved while the subscription was gone.

## Cost at 3, 100 and 1000 receivers

| Cost | Per receiver | 1000 receivers |
|---|---|---|
| Steady state | one idle socket, ~60 B heartbeat per 15 s | ~4 MB of socket buffers at the site; no requests |
| Per release | one event (~size of the pointer) | one event per receiver, written by the site's process |
| Per release, with per-host leaves | head (~300 B) + the node's own leaf (1–3 KiB) | ~2–3 MB per release, ~170 MB/day at 74 releases/day |
| Per release, **without** leaves (today) | the full pointer (11.5 KiB now; grows with the fleet) | grows with the fleet — this is the O(N²) cost the leaves remove |

One notifier per site, not one global: a site is tens to a few hundred receivers, which is what
a thread-per-subscriber server is sized for and the same topology the caches already use. A
single global notifier at 1000 receivers would work (idle sockets are cheap) but concentrates
every reconnect on one box; the design does not require either shape.

## Operating

```console
# the notifier, beside the origin's channel file (behind nginx/tunnel TLS)
nixdeploy notify --dir /var/lib/nixdeploy-origin --file channels/stable.json \
                 --listen 127.0.0.1:9119 --heartbeat 15

# a receiver's config gains:
#   "notify": { "url": "https://rollout.example.org/nixdeploy/events" }
# and its unit becomes `nixdeploy watch` instead of the timer.
```

Probe: `GET /healthz` returns `{"version":N,"digest":"sha256:..."}` for the last snapshot the
notifier took. A digest that stops changing across a known publication means the notifier is
not seeing the file (wrong `--dir`, wrong mount), not that the publication is broken.

## Failure modes

| Failure | Effect | Why it is safe |
|---|---|---|
| Notifier down | subscription retries; one verified head read per backoff step | the signed pointer is the truth; nothing unsigned can be activated |
| Node's connection silently dead | read timeout (60 s) ends the stream; reconnect reads the head | the notifier heartbeats every 15 s |
| Notifier sends a stale or forged head | the triggered run fetches and verifies the real pointer; a forgery fails verification | the event is not trusted |
| Event lost while a long activation runs | the next event or the next reconnect triggers a run; the run is idempotent (`AlreadyCurrent`) | convergence is a function of the signed target, not of the message count |
| Notifier is the compromised host | withhold/replay of signed data only | no key, no state, no root on any receiver |

## What is deliberately not here

- **No reverse channel.** The notifier never learns which receivers are connected, and no
  receiver reports to it. Health evidence is the separate, unsigned `receiver.report` upload
  (`docs/rings.md`).
- **No per-host personalisation.** The notifier sends the same bytes to every subscriber. A
  per-host head requires per-host signed leaves; that is a publisher/schema change, not a
  notifier change.
- **No TLS in the process.** It binds a loopback port; TLS is the cache front's or tunnel's
  job, as it already is for the pointer.
- **No timer fallback inside the watcher.** A receiver that wants both mechanisms sets neither
  `notify.url` (timer) or runs the oneshot by hand; the two unit shapes are exclusive by
  construction so a machine cannot quietly poll *and* subscribe.
