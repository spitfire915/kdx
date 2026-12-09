# kdx-dissect, a capture decoder

`kdx-dissect` is described in its
[crate README](../../crates/kdx-dissect/README.md). It marks a payload that
[kdx-proto](../../crates/kdx-proto/README.md) decodes with a `=` summary line.

```sh
cargo run -p kdx-dissect -- captures/first-connect.pcapng --password 'lab-only-pw!1'
```

## What it handles

- Server connections, and the transfer connections that attach to them, using
  the session keys from the capture's
  [105 Server Info](../protocol/messages/session.md#m105) messages.
- Tracker sessions and the UDP registrations sent to a tracker.
- Client to client (DCC) connections and GConsole.

A session is encrypted under the account key, so the dissector needs the
password: give each candidate with `--password` (repeatable) and it picks the
one whose proof matches. The empty password is always tried.

## Options

| Option | Meaning |
|---|---|
| `--password`, `-p` | A candidate account password |
| `--export DIR` | Write each connection's reassembled streams to DIR, named by source port, for use as test fixtures |
| `--audit` | After each payload, say whether its codec re-encodes it byte for byte |
| `--inventory` | Print only a fenced list of every hello, proof, message and registration, one line per frame: `frame  direction  client -> server  what`. The direction of a UDP registration is `C->T`, server to tracker, and its addresses are the sender's and the tracker's. A data header reads `414 Download File (D) data header, 6 bytes`, with the size of the data after it. A connection that cannot be read further ends with a `stopped:` line, such as `stopped: no candidate key matches the client's proof; try --password`. |
| `--client-port`, `--server-port`, `--tracker-port`, `--gconsole-port` | Where each kind of service listens, if not on the default |

## The audit

`--audit` decodes each payload with its `kdx-proto` type, encodes it again, and
compares. A payload is the same, has `no codec`, has `trailing` bytes after the
message, or is a `mismatch`, which is a codec bug. `crates/kdx-dissect/tests/captures.rs` runs the audit over every
capture and lists the types with no codec in `NO_CODEC`.

The captures themselves, and how they are made, are in
[lab/README.md](../../lab/README.md). The message layouts are in [the protocol
reference](../protocol/README.md).
