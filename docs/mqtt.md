# MQTT topics and payloads

The format has the version 1, which is part of every topic. A change that
breaks a reader of it gets a new number.

## Topics

| Topic | Holds |
|---|---|
| `tase2/v1/<partner>/<domain>/<point>` | The latest value of a point |
| `tase2/v1/<partner>/$status` | The connection to the partner |

A point outside of any domain has an empty level: `tase2/v1/centre//frequency`.
Within a name, `%`, `/`, `+`, `#` and NUL are written as `%25`, `%2F`, `%2B`,
`%23` and `%00`, so a topic always has these levels and never holds a wildcard.

## Value of a point

```json
{
  "v": 49.98,
  "q": "VALID",
  "src": "TELEMETERED",
  "ts": "2026-12-22T13:54:07.000Z",
  "tq": "VALID",
  "nv": false,
  "rx": "2026-12-22T13:54:08.120Z",
  "av": "CURRENT",
  "since": "2026-12-22T09:00:00.000Z",
  "seq": 18231,
  "hist": false
}
```

| Field | Meaning |
|---|---|
| `v` | The value: a number; for a state point the two bits, 0 to 3. `"NaN"`, `"Infinity"` or `"-Infinity"` where JSON has no number. `null` if none has ever arrived |
| `q` | `VALID`, `HELD`, `SUSPECT` or `NOTVALID`: what the partner said, as long as it stands; otherwise `NOTVALID` |
| `src` | Where the partner has the value from: `TELEMETERED`, `CALCULATED`, `ENTERED`, `ESTIMATED` |
| `ts` | The partner's time, UTC. `null` if it sends none or does not vouch for it; never filled with another time |
| `tq` | `INVALID` if the partner does not vouch for its time |
| `nv` | The partner's normal value flag |
| `rx` | When the gateway received the value |
| `av` | Why the value stands or does not: `WAITING` (none has arrived since the gateway started), `CURRENT`, `DISCONNECTED`, `NOT_AT_PARTNER` |
| `since` | Since when `av` is so, by the gateway's clock |
| `seq` | A number that grows with every message of the gateway |
| `hist` | `true` for a message that is sent late, from the buffer |

`src`, `tq`, `nv` and `rx` are `null` while no value has arrived. Such a
message takes the place of what a broker still holds from an earlier run of the
gateway. The gateway does not clear the topics of a point that has been taken
out of the point list: their last message stays at the broker until someone
removes it there.

## Connection

```json
{
  "state": "ACTIVE",
  "connection": {
    "last_report": "2026-12-22T13:54:08.120Z",
    "table_id": "BT-7",
    "failed_connects": 0,
    "lost_connections": 1,
    "bad_messages": 0
  }
}
```

`state` is `DISCONNECTED`, `CONNECTING`, `CHECKING_TABLE`, `TRANSFER_SETS`,
`SYNC`, `ACTIVE` or `LOCKED`. `{"state": "OFFLINE"}` is what the broker sends
out when the gateway is gone: then nothing else it has retained can be relied
on.

## Schemas

`crates/gw-mqtt/schema/point.schema.json` and `status.schema.json` (JSON Schema
2020-12). The tests check every message they make against them.
