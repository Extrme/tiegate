# OPC UA library: `async-opcua` (T-39)

Version **0.20.1**, pinned exactly: it is before 1.0 and may change its
interface. The gateway puts its own layer in front of it (`gw-opcua`).

The points marked *checked* are tests in
`crates/gw-opcua/tests/library.rs`; a new version is taken only if they pass.
They use the library's **own client**, which shares code with the server.
Independent clients are the "Done when" of T-41 and are not covered here.

A minimal server with one changing node:

```sh
cargo run -p gw-opcua --example minimal
```

## Supported

| Need | Result |
|---|---|
| Subscriptions | checked |
| Status codes for every row of the quality mapping | checked, the value stays with a `Bad` status |
| Source time as given, and left empty if there is none | checked, the server does not fill it in |
| Changes in quick succession | **only partly**, see *Sampling* below |
| Writing | refused with `Bad_NotWritable`, checked |
| `Basic256Sha256` and `Aes256_Sha256_RsaPss`, `SignAndEncrypt` only | checked: the server refuses sessions over sign-only or unsecured channels. It always lets an unsecured channel ask for its endpoints |
| Anonymous off, users by certificate | checked |
| Unknown client certificate | refused and stored in `pki/rejected`; moving it to `pki/trusted` lets the client in without a restart, checked |
| 5,000 nodes, 500 changes a second | checked for one minute, see below |

## Load

One server and one client in one process, release build, five subscriptions of
1,000 items, latency from setting a value to receiving it, by a monotonic
clock:

| System | Median | 99 % | Most | Resident memory |
|---|---|---|---|---|
| Windows 11, x86_64 | 83 ms | 95 ms | 105 ms | not measured |
| Linux, x86_64 (container on that machine) | 94 ms | 96 ms | 102 ms | 32 MB before following, 58 MB after, client included |

The target is 2 s. Most of the latency is the publishing interval of 100 ms.

```sh
cargo test --release -p gw-opcua --test library the_load -- --ignored --nocapture
```

## Sampling

The library applies a monitored item's sampling interval to the **source
times** of the values, before the queue: a value whose source time is too close
to the last one, the same or earlier is parked, and the next one takes its
place. Nothing marks what was dropped.

- With `min_sampling_interval_ms = 0` set on the server **and** a client that
  asks for a sampling interval of 0 and a queue, every change arrives
  (checked).
- A client that asks for an interval, or for -1 (the publishing interval),
  gets samples: it does not see every change. .NET clients ask for -1 unless
  told otherwise.
- For such a client, a source time **ahead of the server's clock** holds back
  what follows it until the server's clock has passed it (checked). A value
  without a source time is never held back (checked).

For an exact behaviour independent of the client, the library would have to be
changed.

## What a client sees (T-41)

The mapping is a proposal, to be agreed with the operators of the OPC UA
clients.

| Partner | Status code |
|---|---|
| VALID, TELEMETERED or CALCULATED | `Good` |
| VALID, ENTERED | `Good_LocalOverride` |
| VALID, ESTIMATED | `Uncertain` |
| HELD | `Uncertain_LastUsableValue` |
| SUSPECT | `Uncertain` |
| NOTVALID | `Bad` |
| Connection lost | `Bad_NoCommunication` |
| Point missing at the partner | `Bad_ConfigurationError` |

A status code does not tell all of the quality apart, so each point has a
property `Quality`, text such as `VALID, CALCULATED`, followed where it applies
by `NORMAL_VALUE`, `TIME_INVALID` and `TIME_AHEAD`.

A value has **no source time**:

- when the partner does not vouch for its time,
- when the connection is lost or the point is missing: that is our finding,
  and with the old time a historian would file it over the good value,
- when the partner's time is more than 1 s ahead of the gateway's clock
  (`TIME_AHEAD`): a sampling client would else see nothing new until the
  gateway's clock had passed it.

To see **every change of a state point**, a client asks for a sampling interval
of 0 and a queue (at most 10).

## Missing, to be built by us

- **Certificate trust** is per file. No chain to a CA is followed and no
  revocation list is read. The library accepts an own `CertificateValidator`
  if the operators need that (T-42).
- **Users:** the built-in authenticator reads the users' certificates when the
  server starts. Adding one without a restart needs an own `AuthManager`. It
  also **accepts an expired user certificate**, checking only the signature and
  which certificate it is, and announces `Basic128Rsa15` (RSA with SHA-1) for
  the login signature even on the newer endpoint. An own `AuthManager` can
  announce another policy, and has to read the certificate to check its date.
- **Withdrawing trust** does not end a session that is already open: the
  certificate of a client is checked when it creates one.

## To keep in mind

- **The namespace of the points must differ from the application URI.** The
  library keeps the application URI as a namespace of its own; nodes put there
  can be neither followed nor written (`Bad_ServiceUnsupported`).
- **A status without a value is dropped.** The node then reads as good. A point
  that has no value gets an empty one (`Variant::Empty`) beside its status.
- **A certificate or key the server cannot read is only logged.** It would then
  run with fewer users than configured, so `gw-opcua` checks them itself.
- **A new source time alone is not reported.** This is OPC UA's default data
  change filter: value or status must change. A client that wants every time
  asks for it in its filter.
- **Several values of one node in one `set_values` call** arrive as the last
  only, because the library reads the node again when it notifies (checked).
- **A new `Variable` reads as `Good`** with the value it was made with until a
  value is set.
- **Default limits,** all settable: 20 sessions, 10 subscriptions a session,
  1,000 monitored items a subscription, a queue of at most 10 per monitored
  item, publishing not faster than 100 ms. A client that follows all 5,000
  points needs five subscriptions.
- Build the server with `ServerBuilder`; `ServerConfig::new` also sets a
  discovery server to register with.

## Risks

- **A stranger can make the server's memory grow** without logging in: over
  the unsecured channel it asks for the endpoints again and again and reads no
  answer. The library queues the answers without a limit; 40,000 of them took
  about 130 MB (Windows). Until that is changed in the library, a firewall has
  to decide who reaches the port.
- The server's own certificate, made at the first start, **lasts 365 days and
  is not renewed** (T-42).
- Before 1.0, with two listed authors.
- Its decoders read untrusted network input. We have not fuzzed them; their
  size limits are its defaults.
- By its source, not checked: TCP connections are not limited, only sessions.
  It stores at most 200 rejected certificates, so strangers can fill that
  folder, and a new client is then no longer stored there to be trusted.
- **Licence MPL-2.0**, unlike the rest of the dependencies. It binds changes to
  the library's own files only. `deny.toml` needs an exception for each of its
  nine crates once the gateway itself depends on it (T-40), and one for
  `foldhash` (Zlib) that it brings along.
- **RUSTSEC-2023-0071** (timing side channel in the `rsa` crate): does not
  affect this version, which uses `rsa` 0.10, where it is fixed.
- **RUSTSEC-2026-0543:** `chrono`, which it uses, is marked unmaintained.
  `cargo audit` warns and passes.
