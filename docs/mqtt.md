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

The point list can give a point a topic of its own (`mqtt_topic`), written as it
is to be published, or leave the point out of MQTT (`mqtt` is `no`). No two
published points share a topic, none takes the topic of a status, and an own
topic holds no `+` or `#`, has no empty level and does not begin with `$`.

## How it is published

- MQTT 5 over TLS; the gateway shows a client certificate and takes the
  broker's only if the configured authority signed it and it is for the host
  name given. Certificates are read when the gateway starts, and when a reload
  changes the settings of `[mqtt]`.
- Every message has QoS 1. The status and the current values are retained, so
  a new subscriber gets the latest value of every point at once.
- One connection for each partner, with the client identifier
  `<client id>-<partner>`. Its last will is `{"state": "OFFLINE"}` on the
  partner's status topic, sent by the broker when the gateway is gone without
  saying so: at once if its process dies, after 15 s if the network does. A
  gateway that stops says it itself; if the broker does not confirm that in
  time, the gateway drops the connection and leaves it to the last will.
- On every connection the gateway sends the status, then the latest of every
  point, since the broker may have lost what it retained. What changes from
  then on follows at once and is retained.
- Beside that the gateway replays what was in the buffer before the connection,
  oldest first and at most 1,000 messages a second for each partner (a
  setting). No more than 16 of them wait for the broker's confirmation at a
  time (a setting), so that what happens now is not queued behind them; over a
  slow link the replay is slower for it. It has `"hist": true` and is not
  retained, so it never stands in place of what is newer. A reader takes it as
  the record of what happened, not as how things are now.
- A message the broker refuses, by its rights or because it is too large for
  it, is counted and logged as an error. It stays in the buffer and is sent
  again on the next connection, until the room is needed for others.
- The gateway subscribes to nothing.

The last will has limits that come with MQTT. A broker that itself is killed or
restarted while the gateway is gone may keep the last status it had, `ACTIVE`
included, until a gateway connects again. So does a broker whose rights do not
let the gateway write its status. A broker that stops reading without saying
how many messages it takes at once (`max_inflight_messages 0` in Mosquitto) may
not be noticed until its own keep alive ends the connection.

## The buffer

Every change of a point is written to a file on disk, one for all partners, and
taken out of it only when the broker has confirmed it. It survives a restart of
the gateway and holds the partners' data, so it is made readable for the
gateway's user alone.

- Each partner has a limit of its own, in bytes of records. The file is larger
  than the limits add up to, and keeps the size it has reached.
- At the limit, what the broker has refused is discarded first, then the oldest
  measured values, then the oldest state changes. All are counted, and logged
  as a warning.
- While the file cannot be written, such as on a full disk, that is logged,
  nothing is published from it, and up to 10,000 state changes per partner wait
  in memory. The buffer is opened again with every new attempt.
- Changes are gathered for 50 ms before they are written. A gateway that is
  killed loses what was not yet written; one that is stopped writes it first.
- A record that was sent but not confirmed, or confirmed just before the
  gateway ended, is sent again, with the same `seq`.
- Should the buffer give up a change before it was sent, the point is told as
  it then is, so that the retained value is current. The changes in between are
  lost to the broker, and counted.

### Rights at the broker

The account of the gateway needs to write its own topics and nothing else. For
Mosquitto, with `use_identity_as_username` and a gateway certificate named
`gateway`:

An own topic outside of `tase2/v1/` needs a line of its own, such as
`topic write plant/#`.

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
| `av` | Why the value stands or does not: `WAITING` (none has arrived since the gateway started), `CURRENT`, `DISCONNECTED`, `NOT_AT_PARTNER`, `NO_VALUE` (the partner is connected and gives no usable value: an access error, or a value that cannot be read) |
| `since` | Since when `av` is so, by the gateway's clock |
| `seq` | The number of the state the message carries, over all points, partners and restarts, as long as the buffer file is kept. The same state sent again has the same number, so a reader drops what it has seen by `seq` alone. Numbers do not arrive in rising order, since what happens now overtakes the replay: remember which were seen, not only the highest |
| `hist` | `true` for a message that is sent late, from the buffer |

`src`, `tq`, `nv` and `rx` are `null` while no value has arrived. Such a
message takes the place of what a broker still holds from an earlier run of the
gateway.

Where a point has been taken out of the point list, switched off for MQTT or
given another topic, or a partner has been taken out of the configuration, the
gateway clears the topic it no longer uses: it publishes an empty retained
message there, with which a broker forgets what it holds. A subscriber that is
connected gets that empty message too. The buffer notes which topics hold a
message, so this is also done after a restart; with a new buffer file, or after
a move to another broker, what an older one holds stays until someone removes it
there.

## Connection

```json
{
  "state": "ACTIVE",
  "connection": {
    "last_report": "2026-12-22T13:54:08.120Z",
    "table_id": "BT-7",
    "failed_connects": 0,
    "lost_connections": 1,
    "bad_messages": 0,
    "time_implausible": false
  }
}
```

`time_implausible` is `true` while the partner's timestamps cannot be right: its
clock or the gateway's is off. The times of the points are published as they
came.

`state` is `DISCONNECTED`, `CONNECTING`, `CHECKING_TABLE`, `TRANSFER_SETS`,
`SYNC`, `ACTIVE` or `LOCKED`. `{"state": "OFFLINE"}` is what the broker sends
out when the gateway is gone: then nothing else it has retained can be relied
on.

## Schemas

`crates/gw-mqtt/schema/point.schema.json` and `status.schema.json` (JSON Schema
2020-12). The tests check every message they make against them.
