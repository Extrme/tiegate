# Contributing to TieGate

## Licence

TieGate is licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT licence](LICENSE-MIT), at your option. Unless you state otherwise, any
contribution you submit is licensed the same way, without extra terms.

## Never commit

- **Standards texts:** no text, tables, figures or ASN.1 modules copied from
  IEC, ISO or ITU-T documents. Refer to clause numbers and write comments in
  your own words.
- **GPL code:** nothing from libIEC61850 or FreeTase2 (GPLv3). They may only
  run as external test processes and are never part of a delivered package.
- **Partner data:** bilateral table, point lists, addresses, certificates, real
  captures. Tests use invented points. Real files belong in `local/`, which is
  git-ignored.
- **Secrets:** private keys and passwords. Configuration refers to them by path.

## Conformance wording

The standards texts have not been bought. Write "tested with …", never
"conforms to IEC 60870-6".
