# Seedpipe patch

Source pinned to librqbit-bencode 9.1.0, from rqbit commit
`4309d38769ef93f6ee4f01a1ab147009a197fa8f`.

Seedpipe uses checked decimal parsing for bencode integers and byte-string
lengths. The patch applies to the peer, DHT, tracker, and metainfo decoding
paths through Cargo's dependency override.

The dynamic-value tests use a self-contained fixture because the published
crate does not include the fixture from the rqbit workspace.

## Modified files

Compared with the published librqbit-bencode 9.1.0 crate, these files differ.
Each modified source file starts with a "Modified by the seedpipe authors"
line, as the Apache License, Version 2.0, section 4(b) asks.

- `src/deserialize.rs`: integers and byte-string lengths are parsed with
  `atoi`'s checked functions, so an out-of-range value is an error instead of
  wrapping; the length slice is bounds-checked instead of `get_unchecked`; a
  test for the out-of-range values.
- `src/bencode_value.rs`: tests only; they read an inline fixture instead of a
  `.torrent` file from the rqbit workspace.
- `Cargo.lock`: a newer patch release of three dependencies.

`LICENSE`, `NOTICE` and this file were added; `.cargo_vcs_info.json` and
`Cargo.toml.orig` from the published package were left out.
