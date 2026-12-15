# Seedpipe patch

Source pinned to librqbit-dht 9.1.0, from rqbit commit
`4309d38769ef93f6ee4f01a1ab147009a197fa8f`.

The DHT worker's receive loop skipped the one-datagram errors `recv_from`
returns on Windows, and stopped the whole worker for any other error. macOS
and the BSDs report an ICMP error that came back for an earlier `send_to` the
same way, as the next `recv_from`'s error: EHOSTUNREACH, ENETUNREACH,
ECONNREFUSED, EHOSTDOWN or ENETDOWN (Linux too, with IP_RECVERR). A route that
went away while a Mac slept or changed networks was enough to stop the DHT
("framer failed: Recv(... HostUnreachable ...)") until seedpipe's supervisor
rebound it. The patch skips those errors on Unix as well; the socket's pending
error is cleared by reporting it, so the loop goes on receiving.

On macOS, a socket may also report EADDRNOTAVAIL while receiving. The worker
waits briefly and retries up to three times. A successful receive resets the
budget. A persistent receive error still ends the worker so the supervisor
can replace the socket.

## Modified files

Compared with the published librqbit-dht 9.1.0 crate, this file differs. It
starts with a "Modified by the seedpipe authors" line, as the Apache License,
Version 2.0, section 4(b) asks.

- `src/dht.rs`: classifies Unix datagram errors and bounds retries for macOS
  address errors, with tests for both decisions.

`LICENSE`, `NOTICE` and this file were added; `.cargo_vcs_info.json`,
`.cargo-ok` and `Cargo.toml.orig` from the published package were left out.
