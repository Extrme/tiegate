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
| Changes in quick succession | checked: seven in a row all arrive with a queue of 10 |
| Writing | refused with `Bad_NotWritable`, checked |
| `Basic256Sha256` and `Aes256_Sha256_RsaPss`, `SignAndEncrypt` only | checked; unsecured and sign-only connections are refused |
| Anonymous off, users by certificate | checked |
| Unknown client certificate | refused and stored in `pki/rejected`; moving it to `pki/trusted` lets the client in without a restart, checked |
| 5,000 nodes, 500 changes a second | checked for one minute, see below |

## Load

One server and one client in one process, release build, five subscriptions of
1,000 items, latency from the source time to receipt:

| System | Median | 99 % | Most | Resident memory |
|---|---|---|---|---|
| Windows 11, x86_64 | 84 ms | 95 ms | 101 ms | not measured |

The target is 2 s. Most of the latency is the publishing interval of 100 ms.

```sh
cargo test --release -p gw-opcua --test library the_load -- --ignored --nocapture
```

## Missing, to be built by us

- **Certificate trust** is per file. No chain to a CA is followed and no
  revocation list is read. The library accepts an own `CertificateValidator`
  if the operators need that (T-42).
- **Users:** the built-in authenticator reads the users' certificates when the
  server starts. Adding one without a restart needs an own `AuthManager`.

## To keep in mind

- **The namespace of the points must differ from the application URI.** The
  library keeps the application URI as a namespace of its own; nodes put there
  can be neither followed nor written (`Bad_ServiceUnsupported`).
- **A new source time alone is not reported.** This is OPC UA's default data
  change filter: value or status must change. A client that wants every time
  asks for it in its filter.
- **Default limits,** all settable: 20 sessions, 10 subscriptions a session,
  1,000 monitored items a subscription, a queue of at most 10 per monitored
  item, publishing and sampling not faster than 100 ms. A client that follows
  all 5,000 points needs five subscriptions. State changes faster than the
  client publishes are only all kept if it asks for a queue, at most 10.
- Build the server with `ServerBuilder`; `ServerConfig::new` also sets a
  discovery server to register with.

## Risks

- Before 1.0, with two listed authors.
- Its decoders read untrusted network input. We have not fuzzed them; their
  size limits are its defaults.
- **Licence MPL-2.0**, unlike the rest of the dependencies. It binds changes to
  the library's own files only. `deny.toml` needs an exception for each of its
  nine crates once the gateway itself depends on it (T-40), and one for
  `foldhash` (Zlib) that it brings along.
- **RUSTSEC-2023-0071** (timing side channel in the `rsa` crate): does not
  affect this version, which uses `rsa` 0.10, where it is fixed.
- **RUSTSEC-2026-0543:** `chrono`, which it uses, is marked unmaintained.
  `cargo audit` warns and passes.
