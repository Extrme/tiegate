# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

TieGate reads data from a partner control centre over **TASE.2 / ICCP (IEC 60870-6)** and passes it on through an **OPC UA server** and an **MQTT 5 client**. It is written in Rust, with a TASE.2 client developed from scratch, and runs on Linux (x86_64 and ARM64).

Plans and tasks live in **AmperFlow** (product *TieGate*, projects 1 to 5). Read the task and its feature before you start: they hold defaults, edge cases and the "Done when" line, which are not repeated here.

**Status:** the Cargo workspace exists (T-7), the crates are being filled task by task. Parts of the commands and crates below describe the planned state; update this file when reality differs.

## Working rules

- Always work in a GitHub stack (`gh stack`, extension `github/gh-stack`): one stack per AmperFlow feature, one `claude/<task>` branch per task, in implementation order.
  - Start with `gh stack init claude/<task>` from an up-to-date `main`; add each further task with `gh stack add claude/<task>`.
  - Every task gets its own pull request: `gh stack submit --auto --open`, then give the PR a title and description that explain the change. A single task is a stack of one.
  - Keep the stack current with `gh stack sync` / `gh stack rebase`.
  - Never commit or push directly to `main`, and never merge: merging is the reviewer's job.
- **Review**: every implementation is reviewed by a fresh subagent with model `opus` (not a fork), which gets the AmperFlow task and the branch diff. Fix confirmed findings on the same branch and run the affected tests again. List findings you don't fix in the PR description, with the reason.
- Start commit messages and PR titles with the AmperFlow task id (e.g. `T-10: …`).
- Don't settle an open decision (see below) in code. Ask the owner.

## Never commit

- **Partner data:** bilateral table, point lists, addresses, certificates, real captures. Tests use invented points. Real files belong in `local/`, which is git-ignored.
- **Standards texts:** no text, tables, figures or ASN.1 modules copied from IEC, ISO or ITU-T documents. Refer to clause numbers and write comments in your own words.
- **GPL code:** nothing from libIEC61850 or FreeTase2 (GPLv3). They may only run as external test processes.
- **Secrets:** private keys and passwords. Configuration refers to them by path.

## Commands

From the repo root, once the workspace exists (T-7):

```sh
cargo build
cargo test                                     # all tests
cargo test -p tase2-ber <name>                 # one crate, tests matching <name>
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo deny check                               # licences and forbidden crates
cargo audit                                    # known vulnerabilities
cargo check --locked --manifest-path fuzz/Cargo.toml --all-targets   # as CI does; new dependencies change fuzz/Cargo.lock
scripts/build-deb.sh <target> dist             # on Linux, after a release build and `cargo cyclonedx`
```

`docs/manual.md` is the operations manual: a changed alarm message, metric, setting or path is changed there too.

The Debian package and its systemd unit are in `packaging/`. CI installs it and runs it as a service (`scripts/try-package.sh`, only for a host that is thrown away). The service may write only below `$STATE_DIRECTORY`, so what the gateway writes is relative to that folder, not to the configuration's.

Run `fmt`, `clippy` and `test` before every commit; CI (T-8) treats warnings as errors. Fuzz targets (`cargo-fuzz`) run nightly in CI, not per commit.

## Architecture

One process, `gatewayd`, on Tokio. Data flows from top to bottom:

```text
Partner control centre / tase2-sim (tests only)
  -> tase2-osi     TPKT, COTP, Session, Presentation, ACSE
  -> tase2-mms     MMS services, outstanding requests
  -> tase2-client  table check, data sets, transfer sets, reports
  -> gw-core       process image, mapping, quality, timestamps
       -> gw-opcua   OPC UA server, read-only
       -> gw-mqtt    MQTT 5 client with redb buffer
```

| Crate (`crates/`) | Role |
|---|---|
| `tase2-ber` | BER reader and writer, shared by `tase2-osi` and `tase2-mms` |
| `tase2-osi`, `tase2-mms` | Protocol layers, used by both the client and the simulator |
| `tase2-client` | TASE.2 client |
| `tase2-cli` | The read-only command line tool, with the gateway's configuration format as partner profile |
| `tase2-sim` | Simulated partner with fault injection, tests only |
| `gw-core` | The only crate that connects TASE.2, OPC UA and MQTT, which don't know each other |
| `gw-opcua`, `gw-mqtt` | Outputs. Third-party crates (`async-opcua`, `rumqttc-next`) stay behind our own layer or trait so they can be replaced |
| `gatewayd` | The binary. `gatewayd check` validates the configuration without connecting; `gatewayd reload` has the running one take over its files |
| `gw-ui` | `tiegate-ui`, the configuration UI: a service of its own, HTML rendered in Rust with a little hand-written JavaScript (no build step). It reaches the gateway only through the two files and the exchange folder (`gw_core::exchange`) |

Configuration is TOML (connections, partner profiles) plus CSV (point list).

### Rules that must not regress

**Safety**
- Every own crate carries `#![forbid(unsafe_code)]`. Pure Rust: no bindings to C protocol stacks, no C database.
- Version 1 cannot control anything: OPC UA nodes are read-only, MQTT subscribes to nothing, `tase2-cli` has no write command. The client does write to the partner's server, but only to manage its own data sets and transfer sets. It never deletes data sets without our name prefix.

**Decoders** handle untrusted network input
- Limit length and nesting before allocating memory. Bad input returns an error, never a panic.
- Every decoder gets fixed byte tests, encode/decode round trips (`proptest`) and a fuzz target in the same task.
- In BER bit strings, bit 0 is the **most significant** bit of the byte.

**Data**
- Quality is never dropped: validity, origin and time quality reach both outputs. Outputs read the same process image and don't convert values.
- If the partner marks its time as invalid, `source_time` stays empty. Never fill it with the receive time, and never correct partner timestamps.
- When a partner disconnects, all its points become invalid at once; the last value stays readable.
- State changes are never merged and never lost silently: a loss at a configured limit raises an alarm and is counted. Measured values may be replaced by newer ones, which is counted too.

**Connections**
- Who opens the TCP connection says nothing about who is the client. Everything works on outgoing and incoming connections.
- All channels are bounded. A hanging broker must not slow down OPC UA or TASE.2.
- Every partner request gets an answer: Identify and Conclude normally, everything else a clean rejection.
- A wrong table ID or TASE.2 version locks the connection until a person releases it, with no automatic retry. Every other failure reconnects with backoff.
- TASE.2 without TLS needs an explicit setting and logs a warning at every start.

**Partner differences** (TASE.2 version, selectors, AP titles, meaning of State bits and NormalValue) come from the partner profile, never from code. Limits and timeouts are configurable defaults.

**Logs** never contain private keys, passwords or complete point lists.

## Testing

`tase2-sim` plays the partner of a gateway configuration (`cargo run -p tase2-sim -- --config gateway.toml`, changes as lines on standard input). Its tests run a real client session against it over TCP. Each test file also runs over TLS, as a test target of the same name ending in `_tls`, with certificates made at test time; a new test file there needs its `_tls` twin. `tase2-cli`'s `tool.rs` has one too.

`cargo test --release -p gatewayd --test load` is the load generator: it runs `gatewayd run` against the simulator at twice the load target, with an OPC UA client and an MQTT broker, and prints throughput, delays and replaced values (options after `--`). The broker needs Docker, as do the tests that are ignored by default: `cargo test -p gw-mqtt --test broker -- --ignored` and `cargo test -p gatewayd --test run -- --ignored` (end to end).

`tase2-sim` shares its protocol crates with the client, so a green test against it can hide an error both have in common. Protocol work also needs a check by foreign code:

- `tshark` decodes our captured traffic without errors (T-51)
- libIEC61850 as an external process, for everything up to MMS (T-52)
- An independent TASE.2 peer, for the TASE.2 objects (T-3, T-53). The client is not accepted without it.

If a protocol detail is uncertain, say so in the code and the PR instead of guessing. Say "tested with …", not "conforms to IEC 60870-6".

## Open decisions

Check AmperFlow for the current state:

| Decision | Task |
|---|---|
| Partner profile: TASE.2 version, who connects, TLS version | T-1, T-58 |
| Buying the standards texts | T-5 |
| Source of the independent TASE.2 peer | T-3 |
