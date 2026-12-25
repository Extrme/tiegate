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

### A client that asks for -1 can be left with an old value

This is a fault, not just sampling. With -1 the library parks a value until the
next publishing tick, and does not drop it when a newer one makes it
obsolete. Within one publishing interval:

- a value that goes **there and back** (a breaker 1 → 2 → 1) is reported as the
  one in between, and stays so for that client until the point changes again
  (checked);
- a value **without a source time** (the partner does not vouch for it, or
  `TIME_AHEAD`) that follows one with a time is reported before the older one
  (from the library's source).

Reads are right, and so are clients that ask for 0 or for an interval of their
own. A lost partner is not affected, since it has the time of the loss as
source time (checked). Until the library is mended, **clients must not ask for
-1**; .NET clients do unless told otherwise. It cannot be mended from outside:
the library has to be changed or patched, which is not decided.

For an exact behaviour independent of the client, the library would have to be
changed.

## What a client sees (T-41)

The point list can leave a point out of OPC UA (`opcua` is `no`) or give it
another display name (`opcua_name`). Its NodeId and browse name stay as they
are, made from the names of the partner, the domain and the point.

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
| Partner connected, no usable value for the point | `Bad_DataUnavailable` |

A status code does not tell all of the quality apart, so each point has a
property `Quality`, text such as `VALID, CALCULATED`, followed where it applies
by `NORMAL_VALUE`, `TIME_INVALID` and `TIME_AHEAD`. When the connection is
lost, the point is missing or the partner gives no value, the words stay and
the status of the property is that of the value.

The **source time** of a value that stands is the partner's. When the value no
longer stands for one of these reasons, it is when the gateway found out:
with the old time a historian would file the loss over the good value.

A value that stands has **no source time**:

- when the partner does not vouch for its time,
- when the partner's time was more than 1 s ahead of the gateway's clock on
  receipt (`TIME_AHEAD`): a sampling client would else see nothing new until
  the gateway's clock had passed it.

To see **every change of a state point**, a client asks for a sampling interval
of 0 and a queue (at most 10).

## Who gets in (T-42)

- Sessions only with `SignAndEncrypt` and `Basic256Sha256` or
  `Aes256_Sha256_RsaPss`; no anonymous login.
- **Clients:** a certificate nobody has trusted is refused and kept in
  `pki/rejected`, named after its common name and thumbprint. To approve it,
  check the thumbprint with whoever runs the client and move the file into the
  folder `pki/trusted/`, or press "Trust" in the configuration UI, which has the
  running gateway do that. No restart is needed. Under the systemd service the
  store is `/var/lib/tiegate/pki`.
- **Users** log in with a certificate, one of those configured, and only while
  it is valid. `gw-opcua` checks this itself: the built-in authenticator of the
  library accepts an expired certificate and asks for a login signature with
  SHA-1. A user's key is RSA of 2048 to 4096 bits, or the server does not
  start. Refused logins and logins are logged. A new user needs a restart, or a
  reload that changes `users`, which restarts the server.

Not covered:

- **Certificate trust** is per file. No chain to a CA is followed and no
  revocation list is read. The library accepts an own `CertificateValidator`
  if the operators need that.
- **Withdrawing trust** (moving a certificate out of `pki/trusted`) does not
  end a session that is already open: the certificate of a client is checked
  when it creates one. A restart does.
- The same holds for a certificate that **expires** during a session, of a
  client or of a user: the session stays.

## Status of a partner connection (T-43)

For each partner the gateway has these nodes, `partner/%status/…` in the
namespace of the points (`%` within a name is written `%25`, so no point can
have such an identifier):

| Node | Type | Holds |
|---|---|---|
| `State` | String | `DISCONNECTED`, `CONNECTING`, `CHECKING_TABLE`, `TRANSFER_SETS`, `SYNC`, `ACTIVE`, `LOCKED` |
| `LastReport` | DateTime | When the last report arrived, by the gateway's clock |
| `TableId` | String | The bilateral table ID as last read from the partner |
| `FailedConnects`, `LostConnections`, `BadMessages` | UInt64 | Counted since the start |
| `TimeImplausible` | Boolean | The partner's timestamps cannot be right: its clock or the gateway's is off |

Nothing known yet reads as `Bad_WaitingForInitialData`. The values carry no
source time. States that follow each other faster than they are read are not
all seen: the latest counts. The folder is `%status` by browse path and
`Status` by display name.

If whatever writes the status is gone, the nodes keep their last values with
`Bad_NoCommunication`.

`gatewayd run` fills these in from the sessions of the TASE.2 client.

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
