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
