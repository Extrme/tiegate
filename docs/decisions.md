# Decisions

Owner decisions and technical decisions that shape the code. AmperFlow holds the
plan; this file records why the repository looks the way it does.

## Cryptography: aws-lc-rs is the only exception to pure Rust (T-4)

*Owner decision, 2026-12-23.*

`rustls` needs a crypto provider. Both providers maintained by the rustls project
contain C and assembly; the pure Rust provider warns against production use.
An unaudited crypto provider is the larger risk, so `aws-lc-rs` is allowed.

Enforced by `deny.toml`:

- `ring`, OpenSSL, `native-tls`, BoringSSL, mbed TLS, SymCrypt, `graviola` and
  `rustls-rustcrypto` are banned.
- The tools that build or locate C code (`cc`, `cmake`, `bindgen`,
  `pkg-config`) may only be used by `aws-lc-sys`; `gcc` and `vcpkg` not at all.
- Own crates stay `#![forbid(unsafe_code)]`.

A crate that only asks the linker for a system library, or loads one at run
time, slips past the tool bans. Every new `-sys` crate needs a look in review.

A dependency that fails these rules is replaced or configured differently. A new
exception needs a new owner decision.

## Load target (T-6)

*Owner decision, 2026-12-23. The bilateral table is not available yet (T-2), so
the number of points may have to be revised.*

| Quantity | Target |
|---|---|
| Points | 5,000 |
| Changes per second | 500 |
| Delay from the partner to OPC UA and to MQTT | at most 2 s |

The delay includes the transfer set buffer time (default 1 s), which leaves
about 1 s for the gateway and the network. The load generator (T-50) goes up to
twice the target. The load test (T-55) runs at twice the target and must still
keep the 2 s delay. The numbers are not limits in the code: every limit stays
configurable.

## BER codec: our own, not `rasn` (T-10)

*2026-12-23, compared with `rasn` 0.30.*

`tase2-ber` is a small reader and writer of our own.

- **Standards texts:** `rasn` decodes into Rust types that describe the whole
  ASN.1 structure. Writing those types for MMS and ACSE would reproduce the ASN.1
  modules of the standards, which must not enter the repository. Our code names
  only the tags it uses.
- **Limits:** `rasn` stops at a nesting depth of 128 and has no public setting to
  lower it. We need a limit of 16 and every length checked before allocation.
- **Tolerance:** an unknown value from a partner is kept as raw bytes and
  reported (T-19). With `rasn` that needs a raw-value field at every place a
  partner might deviate.
- **Size:** MMS and ACSE use a small part of ASN.1.

The cost is that we maintain the codec and fuzz it ourselves (T-13).

The reader also accepts the indefinite length form on constructed values, which
BER allows. The writer always writes definite lengths.

It rejects, with an error, two forms that BER also allows and that we have not
seen: strings split into segments, and lengths written with more than four bytes.
