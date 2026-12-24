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

## How it is published

- MQTT 5 over TLS; the gateway shows a client certificate and takes the
  broker's only if the configured authority signed it and it is for the host
  name given. Certificates are read when the gateway starts.
- Every message has QoS 1. The status and the current values are retained, so
  a new subscriber gets the latest value of every point at once.
- One connection for each partner, with the client identifier
  `<client id>-<partner>`. Its last will is `{"state": "OFFLINE"}` on the
  partner's status topic, sent by the broker when the gateway is gone without
  saying so: at once if its process dies, after 15 s if the network does. A
  gateway that stops says it itself; if the broker does not confirm that in
  time, the gateway drops the connection and leaves it to the last will.
- On every connection the gateway sends the status, then what changed while
  there was no connection, then the latest of every point, since the broker may
  have lost what it retained. What is late has `"hist": true` and is not
  retained, so it never stands in place of what is newer.
- While the broker is away, changes wait in memory. Changes of measured points
  are merged, those of state points kept up to 10,000 for each partner; a
  buffer on disk, which survives a restart, is T-46. Until then a message on
  its way when the connection ends may be lost, and only the latest is sent
  again.
- A message the broker refuses, by its rights or because it is too large for
  it, is counted and logged as an error. It is not sent again before the next
  connection.
- `seq` starts again at 0 with the gateway until T-47.
- The gateway subscribes to nothing.

The last will has limits that come with MQTT. A broker that itself is killed or
restarted while the gateway is gone may keep the last status it had, `ACTIVE`
included, until a gateway connects again. So does a broker whose rights do not
let the gateway write its status. A broker that stops reading without saying
how many messages it takes at once (`max_inflight_messages 0` in Mosquitto) may
not be noticed until its own keep alive ends the connection.

### Rights at the broker

The account of the gateway needs to write its own topics and nothing else. For
Mosquitto, with `use_identity_as_username` and a gateway certificate named
`gateway`:

```
user gateway
topic write tase2/v1/#
```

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
