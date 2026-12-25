# TieGate operations manual

TieGate reads from partner control centres over TASE.2 (ICCP) and passes the
values on through an OPC UA server and to an MQTT broker. It only reads: it has
no way to control anything at a partner.

- [1. Install](#1-install)
- [2. Connect a new partner](#2-connect-a-new-partner)
- [3. A test partner to practise on](#3-a-test-partner-to-practise-on)
- [4. Daily operation](#4-daily-operation)
- [5. Alarms](#5-alarms)
- [6. Release a locked connection](#6-release-a-locked-connection)
- [7. Replace certificates](#7-replace-certificates)
- [8. Backup, restore and update](#8-backup-restore-and-update)
- [9. Configuration UI](#9-configuration-ui)

## 1. Install

The package is for Debian and Ubuntu, `amd64` and `arm64`:

```sh
sudo apt install ./tiegate_<version>_<arch>.deb
```

It installs the programs `gatewayd` (the gateway), `tase2-cli` (a tool to try a
partner) and `tiegate-ui` (the configuration UI, section 9), the services
`tiegate` and `tiegate-ui` and the users of those names they run as. `tiegate-ui`
is not started unless you set it up.

| Where | What | Who writes it |
|---|---|---|
| `/etc/tiegate/gateway.toml` | The configuration | You |
| `/etc/tiegate/` | The point list, certificates and keys it names | You |
| `/var/lib/tiegate/` | MQTT buffer, captures, OPC UA certificates | The gateway |
| `/var/lib/tiegate-exchange/` | Requests to take over the configuration, and the answers | The gateway, `gatewayd reload` and the UI |
| `/etc/tiegate-ui/` | Settings, certificate and users of the UI | You and `tiegate-ui user` |
| `/var/lib/tiegate-ui/` | Earlier versions of the configuration | The UI |
| `/usr/share/tiegate/` | Example configuration and point list, SBOMs | The package |

Start from the examples. Every key is explained in the example configuration.

```sh
sudo cp /usr/share/tiegate/gateway.example.toml /etc/tiegate/gateway.toml
sudo cp /usr/share/tiegate/points.example.csv /etc/tiegate/points.csv
sudo install -d -o root -g tiegate -m 750 /etc/tiegate/certs
```

Edit the files with `sudoedit`. In `gateway.toml`, the line `points = ...` has to
name your point list, `points = "points.csv"`: the example names the example
list. Then replace the example partner with yours (section 2).

Paths in the configuration are relative to `/etc/tiegate`, with one exception:
what the gateway writes (`buffer`, `pki`, the capture `directory`) is relative to
`/var/lib/tiegate`. The service cannot write anywhere else.

The service reads `/etc/tiegate` as the group `tiegate`. A private key needs to
be readable by that group and by nobody else:

```sh
sudo chown root:tiegate /etc/tiegate/certs/gateway.key
sudo chmod 640 /etc/tiegate/certs/gateway.key
```

The service starts at boot once `gateway.toml` exists. Start it when the partner
is set up (section 2.5).

**If a partner connects to us on port 102** (or any port below 1024), the service
needs one more right:

```sh
sudo mkdir -p /etc/systemd/system/tiegate.service.d
sudo cp /usr/share/tiegate/listen-low-port.conf /etc/systemd/system/tiegate.service.d/
sudo systemctl daemon-reload && sudo systemctl restart tiegate
```

**If a partner's `setup_timeout_s` is above 30,** give a stop more time, or the
service is killed while it still takes back what it set up at the partner, and
reports are lost. Allow three times the largest `setup_timeout_s` and 30 s more.
`sudo systemctl edit tiegate`, then, for `setup_timeout_s = 90`:

```ini
[Service]
TimeoutStopSec=300
```

**Firewall:** let only the OPC UA clients reach the OPC UA port (4840) and only
the partner reach the port it connects to. The OPC UA library can be made to use
a lot of memory by anyone who reaches its port.

## 2. Connect a new partner

### 2.1 Agree with the partner

| To agree | Key in `[[partner]]` |
|---|---|
| TASE.2 version, `2000-08` or `1996-08` | `tase2_version` |
| ID of the bilateral table | `bilateral_table_id` |
| Their domain that holds the table | `domain` |
| Who opens the TCP connection | `connect = "host:port"` (we do) or `listen = "address:port"` (they do) |
| AP titles, AE qualifiers and selectors of both sides | `[partner.local]`, `[partner.remote]` |
| TLS: certificates and the authority that signs them | `[partner.tls]` |
| The points: names, types | the point list |
| Whether their time comes before the value in a point | `discrete_time_first` |
| What the bits of State points and `NormalValue` mean | nothing to set: passed on as received |

The partner's certificate has to name the host written in `connect`, or with
`listen` the name in `partner_name`. A certificate that lists what it may be used
for has to list both server and client authentication.

The point list is a CSV file with a header line. `type` is `real`, `discrete` or
`state`; an empty `domain` means a point outside of any domain:

```csv
partner,domain,name,type
north,PARTNER_1,busbar1_voltage,real
north,PARTNER_1,breaker1_position,state
```

`data_set_prefix` names our data sets at the partner (default `TieGate_`). Two
gateways on one partner domain need different ones.

### 2.2 Check the configuration

```sh
sudo -u tiegate gatewayd check --config /etc/tiegate/gateway.toml
```

It reports every problem with file and line and connects to nothing. Run it as
the service's user: as root it would read a key that the service cannot.

### 2.3 Try the partner with `tase2-cli`

`tase2-cli` uses the same configuration file. Partners often allow one connection
per bilateral table, and with `listen` the tool needs the gateway's port: stop
the service first.

```sh
sudo systemctl stop tiegate
sudo tase2-cli --profile /etc/tiegate/gateway.toml --partner north list
sudo tase2-cli --profile /etc/tiegate/gateway.toml --partner north read busbar1_voltage
sudo tase2-cli --profile /etc/tiegate/gateway.toml --partner north watch
```

- `list` shows the TASE.2 version, the table ID, the supported blocks, and what
  the partner holds. A warning names each point of the list the partner lacks.
- `read NAME` reads one point of the partner's domain (`DOMAIN/NAME` for another
  domain, `/NAME` for one outside of any) and shows it as sent and as understood.
  Compare the value with what the partner's operator sees.
- `watch` sets up data sets and transfer sets and shows the reports until
  Ctrl-C, which removes them again. Ask the partner to change a value.

Most failures say at which layer they happened and, where the partner refuses,
which setting to check:

| Message contains | Look at |
|---|---|
| `layer=TCP TLS:` | Certificates, keys, names, dates (section 7) |
| `layer=TCP`, `did not answer within` | Address, port, firewall; with `listen`, whether they call us |
| `layer=TPKT`, `layer=COTP` | `t_selector`; whether this is a TASE.2 port at all |
| `layer=Session` | `s_selector` |
| `layer=Presentation` | `p_selector` |
| `layer=ACSE` | `ap_title`, `ae_qualifier` |
| `layer=MMS` | The connection works; the partner refuses or does not know a name |
| `Bilateral_Table_ID of the partner cannot be read` | `domain`: it is probably not the partner's domain with the table |
| `the setup did not end in time` | The partner is slow or silent; `setup_timeout_s` |

A wrong table ID or TASE.2 version is told as such. Put it right before you start
the gateway, which would lock the connection.

If a discrete point with a time of whole seconds comes out with value and time
swapped, set `discrete_time_first = true`. It changes nothing else.

### 2.4 The outputs

Fill in `[opcua]` and `[mqtt]`; see [opcua.md](opcua.md) and [mqtt.md](mqtt.md)
for what clients and subscribers get.

- **MQTT** needs the broker's authority (`ca`), a client certificate and its key.
- **OPC UA** needs `host`, the name clients use, and at least one user
  certificate in `users` (RSA, 2048 to 4096 bits).

Also set `[clock] ntp_server` to the NTP server of the host, and `[metrics]`.

### 2.5 Start and verify

```sh
sudo systemctl start tiegate
journalctl -u tiegate -f
curl -s http://127.0.0.1:9464/metrics | grep tiegate_partner_state
```

The connection goes through `CONNECTING`, `CHECKING_TABLE`, `TRANSFER_SETS` and
`SYNC` to `ACTIVE`; the metric of the current state is 1.

An **OPC UA client** is refused the first time, and its certificate is kept. After
you have checked the thumbprint with whoever runs the client, trust it in the UI
(section 9) or by hand:

```sh
sudo ls /var/lib/tiegate/pki/rejected
sudo mv "/var/lib/tiegate/pki/rejected/<name> [<thumbprint>].der" /var/lib/tiegate/pki/trusted/
```

The quotes are needed: the file names hold spaces and brackets. No restart is
needed. The server keeps at most 200 rejected certificates; if a new client's
does not appear, empty `rejected`. Clients must not ask for a sampling interval of -1 (see
[opcua.md](opcua.md)); to get every change of a state point, a client asks for 0
and a queue.

### 2.6 What a point is called in the outputs

The point list has the columns `partner`, `domain`, `name` and `type`. Four more
may be added, each on its own; an empty field is as if the column were missing.

| Column | Meaning | If empty |
|---|---|---|
| `opcua` | The point appears in OPC UA, `yes` or `no` | `yes` |
| `mqtt` | The point is published over MQTT, `yes` or `no` | `yes` |
| `opcua_name` | Display name in OPC UA; the NodeId does not change | Name of the point |
| `mqtt_topic` | Topic in place of `tase2/v1/<partner>/<domain>/<point>` | That topic |

```csv
partner,domain,name,type,mqtt,opcua_name,mqtt_topic
north,EXAMPLE,busbar1_voltage,real,yes,Busbar 1 voltage,plant/busbar1/voltage
north,EXAMPLE,breaker1_position,state,no,,
```

An own topic outside of `tase2/v1/` needs the right to write it at the broker.
`gatewayd check` rejects a topic that two points share or that is that of a
`$status`, one that holds `+` or `#`, has an empty level or begins with `$`, and
it warns about a point that is switched off for both outputs. A changed topic is a new topic to who
subscribes, and the last message stays retained on the old one.

## 3. A test partner to practise on

`tase2-sim` plays a partner from the gateway's own configuration. It is not part
of the package; build it from the source with `cargo build -p tase2-sim`
(the version of Rust is in `rust-toolchain.toml`). The program is then
`target/debug/tase2-sim`.

On the gateway host, or with `gatewayd` and `tase2-cli` from the same build:

**1. Certificates.** A test authority, one certificate for the gateway and one
for the test partner. Never use these outside of a test.

```sh
mkdir -p certs && cd certs
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 90 \
    -subj "/CN=test authority" -keyout ca.key -out ca.pem
printf 'subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n' > names.ext
for who in gateway partner; do
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -subj "/CN=$who" -keyout $who.key -out $who.csr
    openssl x509 -req -in $who.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
        -days 90 -extfile names.ext -out $who.pem
done
cd ..
```

**2. Configuration.** `gateway.toml`, next to the folder `certs`:

```toml
points = "points.csv"

[metrics]

[[partner]]
name = "test"
tase2_version = "2000-08"
bilateral_table_id = "TABLE_1"
domain = "TEST"
connect = "127.0.0.1:10102"

[partner.tls]
certificate = "certs/gateway.pem"
key = "certs/gateway.key"
ca = "certs/ca.pem"
reload_s = 5
```

`points.csv`:

```csv
partner,domain,name,type
test,TEST,voltage,real
test,TEST,breaker,state
```

**3. Start the test partner** in a terminal of its own:

```sh
tase2-sim --config gateway.toml \
    --certificate certs/partner.pem --key certs/partner.key --ca certs/ca.pem
```

It takes commands on its input: `set TEST/voltage 231.5`,
`quality TEST/voltage suspect`, `cut` (ends the connections).

**4. Commission it** as in section 2: `gatewayd check`, then `tase2-cli ... list`,
`read voltage` and `watch`, then `gatewayd run --config gateway.toml` (or the
service, with the files in `/etc/tiegate`). If the service already runs on this
host, stop it first: both would serve the metrics on port 9464.

**5. Practise replacing a certificate** while the gateway runs. Make a new
certificate for the gateway, signed by the same test authority. Do not repeat
step 1: it makes a new authority, which the test partner does not know.

```sh
cd certs
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -subj "/CN=gateway" -keyout new.key -out new.csr
openssl x509 -req -in new.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
    -days 90 -extfile names.ext -out new.pem
```

Then put `new.pem` and `new.key` in place as in section 7. Where the files are
your own and not in `/etc/tiegate`, that is:

```sh
cp new.pem gateway.pem.new && cp new.key gateway.key.new
mv gateway.pem.new gateway.pem && mv gateway.key.new gateway.key
```

## 4. Daily operation

```sh
systemctl status tiegate            # running?
journalctl -u tiegate --since today # what happened
sudo gatewayd reload                # take over changed files
sudo systemctl restart tiegate
```

### Change the configuration while the gateway runs

Edit the files and run `sudo gatewayd reload`. The files are checked as
`gatewayd check` does it; with any problem nothing is changed, and the problems
are printed. Else only what differs from what runs is set up anew, and the
command says what that was. It ends with status 0 when the gateway runs the
files as they are.

| Changed | What happens |
|---|---|
| Points of a partner added or removed, or the type of one | That partner is disconnected and connects again: its values read as not connected until it has synchronised, and what changes there meanwhile is seen only as the latest value |
| A partner added or removed | Only this session starts or ends. What waited for the broker of a removed partner is dropped, and the log says how much |
| Settings of a partner | Only this partner connects again |
| `opcua`, `mqtt`, `opcua_name`, `mqtt_topic` of points | Nodes and topics follow; nothing connects again. What the broker retains on a topic no longer used is cleared |
| `[mqtt]`, but for `buffer` and `buffer_limit_mb` | Only the connection to the broker is made anew; the buffer stays |
| `buffer` | What waits in the old file is not sent |
| `[opcua]` | The OPC UA server restarts; its clients have to connect again |
| `[capture]` | Every partner connects again |
| `[metrics]`, `[clock]`, `state_changes`, `buffer_limit_mb` | Taken over; nothing connects again |

Other partners keep their connections, and subscriptions to OPC UA nodes that
stay keep working. A reload does not release a locked partner (section 6).

The reload looks at the two files only. Where a file they name has changed under
the same name, restart instead: the certificates and key of `[mqtt]`, and the
certificates in `users`. TASE.2 certificates are taken without either (section
7).

The command replaces nothing by itself. Who is in the group `tiegate-config` may
run it without `sudo`, if they can also edit the files. Write a file under
another name and rename it where somebody may reload while you write.

A configuration that `gatewayd check` rejects ends the service with status 78,
and it is not started again until you start it. After any other failure it is
started again after 5 seconds, over and over: some mistakes are only found then,
such as a port that is taken (section 5, captures and start).

The state of each connection is shown by the OPC UA nodes under `%status`, by the
MQTT topic `tase2/v1/<partner>/$status` and by the metrics. Values of a partner
that is not connected read as bad; the last value stays readable.

With `[metrics]`, `http://127.0.0.1:9464/metrics` has among others:

| Metric | Watch for |
|---|---|
| `tiegate_partner_state` | 1 for the current state; alarm when `ACTIVE` is not 1 |
| `tiegate_partner_last_report_age_seconds` | Older than `integrity_s` allows |
| `tiegate_lost_state_changes_total` | Any increase |
| `tiegate_partner_bad_messages_total` | Any increase; lost reports are counted here |
| `tiegate_mqtt_buffer_usable` | 0 |
| `tiegate_mqtt_buffer_bytes`, `..._limit_bytes` | The buffer filling up |
| `tiegate_mqtt_discarded_total`, `tiegate_mqtt_refused_total` | Any increase |
| `tiegate_certificate_validity_seconds`, `tiegate_output_certificate_validity_seconds` | Less than 30 days |
| `tiegate_partner_time_implausible`, `tiegate_clock_off` | 1 |
| `tiegate_clock_unanswered_total`, `tiegate_clock_answer_age_seconds` | Growing |
| `tiegate_reload_failed` | 1: a configuration that passed the check could not be applied. `tiegate_reloads_total` counts all requests by `outcome` |

**Captures.** With `[capture]`, the latest messages of a partner are written as
PCAP files into `/var/lib/tiegate/captures` when something goes wrong, and on
request with `sudo systemctl kill -s USR1 tiegate`. Open them in Wireshark 4.4 or
later. They hold partner data: hand them out only as agreed.

## 5. Alarms

The log names each as below. `journalctl -u tiegate -p warning` does not filter
them, as the service writes all lines at one priority. Search for `WARN`,
`ERROR`, and for what is said at the start: `warning:`, `error:` and
`problem(s)`:

```sh
journalctl -u tiegate | grep -E 'WARN|ERROR|warning:|error:|problem'
```

The certificates of MQTT and of the OPC UA server get no line in the log when
they are about to end: watch the metric.

### Connection to a partner

| Log message | Cause | What to do |
|---|---|---|
| `connecting failed` | The reason names the layer | The table in section 2.3. The gateway tries again by itself, at longer intervals |
| `the connection ended` (information) | The partner or the network ended it | Nothing, if it comes back. Ask the partner if it repeats |
| `the connection is locked`, `locked until a person releases it` | Wrong bilateral table ID or TASE.2 version at the partner | Section 6 |
| `the partner is not trusted any more` | After our files were replaced, their certificate no longer passes: our new `ca` file does not cover it, or the new `crl` revokes it | Check the `ca` file first; then ask the partner for a valid certificate |
| `the setup did not end in time` | The partner is slow or silent | See `setup_timeout_s` |
| `a caller was refused` | Somebody connected to our `listen` port and was not let in | Check that it is the partner: certificate, name, address. Unknown callers: firewall |
| `the partner lacks points of the mapping` | Points of the list are not at the partner; they read as configuration error | Compare names with `tase2-cli ... list` |
| `the partner does not list blocks the client needs` | The partner may not support data sets or transfer sets | Ask the partner which TASE.2 blocks they offer |
| `the partner sent what cannot be taken`, `a message we cannot read`, `a report we cannot decode` | A message is not as expected | Keep the capture; check `discrete_time_first` and the types in the point list |
| `reports were lost`, `reports are being lost` | They came faster than they could be taken | Check the load of the host; if it goes on, report it with the log. The values are asked for again at the next connection and integrity report |
| `values were not taken into the image` | A report held values for points that are not configured as such | Compare the point list with `tase2-cli ... list` |
| `the peer rejected a message of ours`, `an unconfirmed service we do not use`, `a message that does not fit here`, `a request after the conclude`, `an answer to nothing we asked` | The partner's software does something unexpected | If it repeats, keep a capture and report it |
| `a transfer set was not stopped`, `the transfer sets were not stopped`, `the data sets were not removed`, `not all was taken back from the partner` | Ending did not clean up at the partner | The next connection removes our data sets. Tell the partner if they have a limit |

### Certificates and clocks

| Log message | Cause | What to do |
|---|---|---|
| `... expires in N days`, `... has expired`, `... is not valid yet` | A certificate, ours, theirs or the authority's | Section 7 |
| `a revocation list is overdue` | The `crl` file is past its next update | Put the new list in place |
| `the expiry date of ... cannot be read` | An unusual certificate | Check it with `openssl x509 -noout -dates` |
| `the new certificate files are not used: ...` | A replaced file cannot be used; the old ones stay | Read the reason; section 7 |
| `this user certificate is outside of its time` | An OPC UA user's certificate | Section 7 |
| `login refused: ...` | An OPC UA user with an unknown or expired certificate | Add it to `users`, or nothing if it should not get in |
| `... is unknown and untrusted`, `... resides in the rejected directory` | A new OPC UA client, not yet approved | Section 2.5 |
| `the partner's times cannot be right` | Their clock, or ours, is off by more than `time_tolerance_s`. The times are passed on unchanged | Check `timedatectl` here; then ask the partner |
| `the gateway's clock is off` | The host's clock is more than `max_offset_ms` from the NTP server | Put the host's time service right |
| `the gateway's clock cannot be checked` | The NTP server does not answer | Check `ntp_server` and that UDP port 123 gets through |
| `the gateway's own clock is not checked` | No `[clock]` in the configuration | Set it |

### Outputs

| Log message | Cause | What to do |
|---|---|---|
| `no connection to the broker` | Broker down, network, certificates | Check the broker. Changes wait in the buffer until it is back |
| `the broker refuses messages` | The broker does not allow the topic or the message | Check the broker's access rules for `tase2/v1/#` and for every `mqtt_topic` outside of it |
| `records of points that are no longer published are dropped` | A point was switched off for MQTT or removed while changes of it waited for the broker | Nothing |
| `the buffer is full: the oldest records are being discarded` | The broker was away longer than `buffer_limit_mb` holds | Bring the broker back; raise the limit. What was discarded is gone and counted |
| `changes cannot be stored for the broker`, `the buffer cannot be read`, `the buffer cannot be emptied`, `a record in the buffer cannot be read and is dropped` | The disk is full or failing | `df /var/lib/tiegate`; see the system log for disk errors |
| `too much waits for this output: state changes are being lost` | An output did not keep up, `state_changes` was reached | Check the named output. Subscribers should read the current states anew |
| `the broker did not confirm that the gateway is going` | At the end, the broker did not answer | Nothing |
| `the OPC UA server has ended`, `the MQTT publisher has failed`, `the link to the broker is closed`, `the process image is gone`, `nobody keeps the status of this partner any more`, `a partner has failed`, `the session failed` | A part of the gateway stopped | The service is started again. Report it with the log |
| `the connection task failed` | A fault in one connection | It is made anew. Report it with the log |
| `the session did not stop in time`, `the session did not end in time`, `asked again: ending at once` | Ending took too long or was forced | Nothing |

### Reload

| Log message | Cause | What to do |
|---|---|---|
| `the configuration was not taken; nothing was changed` | The files have problems, named in the lines before it | Put them right and reload |
| `the files were changed in between; nothing was taken over` | Somebody else wrote the files while they were being applied | Look at the files and apply again |
| `the configuration could not be applied; the old one runs on` | It passed the check, but for example a port is taken. Partners whose settings changed may have connected again. Where the reason says `it could not be started again`, the OPC UA server or the metrics are off until a reload succeeds: a file the old configuration names is gone, say | Put the reason right and reload. `tiegate_reload_failed` is 1 until a reload succeeds or finds nothing to change |
| `the partner is gone: what waited for the broker is dropped` | A partner was taken out while the broker had not taken all of it; `records` says how much | Nothing, if it was meant |
| `the broker refuses to have a topic cleared` | Its access rules no longer cover a topic of a partner that is gone | Allow it until the log is quiet, or remove the retained message at the broker |
| `the configuration could not be applied` | Neither the new nor the old configuration could be set up | The service ends and starts again with the files as they are. Check them |
| `the exchange folder cannot be written`, `requests cannot be read from`, `a request was not answered`, `what runs is not noted in the exchange folder` | Rights or disk | `ls -ld /var/lib/tiegate-exchange`: `root tiegate-config`, mode 2770 |
| `what is retained for old partners is not cleared`, `clearing what the broker retains has failed` | The buffer cannot be read | Outputs, below. Old retained messages may stay at the broker |

### Captures and start

| Log message | Cause | What to do |
|---|---|---|
| `a capture was not written`, `an old capture was not removed`, `old captures were not removed`, `older captures were not removed` | Disk full or rights in the capture folder | `sudo ls -l` the folder; it belongs to `tiegate` |
| `the configuration has N problem(s)` | See the lines before it | Put them right, then `systemctl start tiegate` |
| `cannot listen at`, `cannot listen on` | The port is taken, or below 1024 without the extra right | Section 1 |
| `the buffer ... cannot be used` | The buffer file is damaged, or not the service's | `sudo ls -l /var/lib/tiegate`. A damaged file can be moved away; what waited in it is lost |
| `the certificate and key of the server ... cannot be made or used` | Only one of the two files is there, or they do not belong together | Section 7, OPC UA server certificate: remove both |
| `capture: cannot make`, `... cannot be read` | A folder or file the service may not reach | Owner and rights (section 1) |
| `listen without remote.ap_title` | Whoever calls with a valid certificate is taken for the partner | Set `ap_title` in `[partner.remote]` |
| `metrics are served to other hosts` | `[metrics] listen` is not local | Make sure only who may can reach it |
| `N point(s) are switched off for OPC UA and for MQTT`, `point ... is switched off ...` | `opcua` and `mqtt` are both `no` | `gatewayd check` names them; switch on or remove |
| `no points`, `there are no points` | A partner without points, or an empty list: it is connected and its names are read, but nothing of it is passed on | Add the points, by hand or on the **Points** page (section 9) |
| `buffer_time_s is longer than time_limit_s`, `interval_s is shorter than buffer_time_s` | The report times do not fit each other | Correct `[partner.reports]` |
| `without TLS` | `insecure_without_tls` is set | Only for a test bench |
| `neither [opcua] nor [mqtt] is configured` | No output | Configure one |
| `captures are not set up` | SIGUSR1 without `[capture]` | Add `[capture]` |

## 6. Release a locked connection

A partner whose bilateral table ID or TASE.2 version is not the configured one is
**locked**: nothing is read and there is no new attempt until a person says so.
This is on purpose: the table ID says which agreement applies.

1. Read the log: it names what was found. State `LOCKED` is in the status.
2. Find out with the partner which is right.
3. If ours is wrong, correct `gateway.toml`, check it and restart:
   `sudo -u tiegate gatewayd check --config /etc/tiegate/gateway.toml && sudo systemctl restart tiegate`.
   A reload is not enough: it keeps the partner locked, also under another name at
   the same address, and when it was taken out and is put back.
4. If theirs was wrong and is corrected now, release without a restart:
   `sudo systemctl kill -s HUP tiegate`

The release applies to every locked partner. If the ID or version is still wrong,
the connection locks again.

## 7. Replace certificates

Check any certificate with
`openssl x509 -in <file> -noout -subject -issuer -dates -ext subjectAltName`.

### TASE.2: ours, the partner's authority, the revocation list

These files are read again while the gateway runs: looked at every `reload_s`
(30 s), and taken once they are the same at two looks, so within about a minute.
With a new certificate or authority the connection is rebuilt; a new revocation
list rebuilds it only if it revokes the partner. No restart.

A new certificate of ours is asked for with a key and a request, which the
authority you agreed on signs. The key never leaves the host:

```sh
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -subj "/CN=<our name>" -keyout new.key -out new.csr
# Send new.csr to the authority; it returns new.pem.
```

The certificate it returns must list both server and client authentication, if it
lists uses, and name what the partner checks.

1. Agree the date with the partner. A new certificate of ours from a **new**
   authority must be trusted by the partner **before** you install it.
2. Write the new files beside the old ones, with the rights of section 1, and
   rename them over the old ones, so that no half-written file is read:

   ```sh
   sudo install -o root -g tiegate -m 644 new.pem /etc/tiegate/certs/gateway.pem.new
   sudo install -o root -g tiegate -m 640 new.key /etc/tiegate/certs/gateway.key.new
   sudo mv /etc/tiegate/certs/gateway.pem.new /etc/tiegate/certs/gateway.pem
   sudo mv /etc/tiegate/certs/gateway.key.new /etc/tiegate/certs/gateway.key
   ```

3. The log says `new certificate files were taken` and then
   `the certificates were replaced, connecting anew`. If only one of certificate
   and key was in place at a look, it says so and takes them at the next one.
4. Check that the state returns to `ACTIVE`.

**The partner's authority changes:** put the old and the new authority into the
`ca` file, one after the other, until the partner has changed; then remove the
old one.

**Revocation lists:** replace the `crl` file; do not append to it.

### MQTT

`ca`, `certificate` and `key` of `[mqtt]` are read at the start. Put the new files
in place, then `sudo systemctl restart tiegate`. Changes that could not be sent
wait in the buffer.

### OPC UA server certificate

The server makes its own certificate at the first start. It **lasts 365 days and
is not renewed**; watch `tiegate_output_certificate_validity_seconds`.

```sh
sudo systemctl stop tiegate
sudo rm /var/lib/tiegate/pki/own/cert.der /var/lib/tiegate/pki/private/private.pem
sudo systemctl start tiegate
```

Every client has to trust the new certificate.

### OPC UA users and clients

- **Users:** change the files named in `users`, then restart.
- **Clients:** move the new certificate from `pki/rejected` to `pki/trusted` after
  its first try (section 2.5), or trust it in the UI. Remove the old one from `trusted`, and restart to
  end sessions made with it.

## 8. Backup, restore and update

**Back up**, and protect the copy as it holds keys:

- `/etc/tiegate` – configuration, point list, certificates and keys
- `/etc/tiegate-ui`, if you use the UI – its settings, certificate, key and users
- `/var/lib/tiegate/pki` – the OPC UA identity and the trusted clients
- `/var/lib/tiegate-ui`, if you want the earlier versions of the configuration
  kept; they hold point lists
- `/etc/systemd/system/tiegate.service.d/`, if it exists – the right for low
  ports, the longer stop

The buffer holds what the broker has not taken yet; a copy of it is of no use
later. Captures are for finding faults. With a new buffer the numbers `seq` of
the MQTT messages start at 0 again: tell the subscribers to forget the numbers
they have seen (see [mqtt.md](mqtt.md)).

**Restore** on a new host: install the package, copy `/etc/tiegate` and the
drop-ins back (`sudo systemctl daemon-reload`), copy `pki` into
`/var/lib/tiegate/` and give it to the service:

```sh
sudo chown -R root:tiegate /etc/tiegate
sudo install -d -o tiegate -g tiegate -m 700 /var/lib/tiegate
sudo cp -r pki /var/lib/tiegate/
sudo chown -R tiegate:tiegate /var/lib/tiegate
sudo systemctl start tiegate
```

With the UI, copy `/etc/tiegate-ui` back too, and give both folders to their
groups again:

```sh
sudo chown -R root:tiegate-ui /etc/tiegate-ui
sudo chgrp -R tiegate-config /etc/tiegate/ui && sudo chmod 2770 /etc/tiegate/ui
sudo chgrp tiegate-config /etc/tiegate
```

**Update:** read what changed, check the configuration with the new version, then
install; the service is restarted.

```sh
dpkg-deb -x tiegate_<version>_<arch>.deb /tmp/new
sudo -u tiegate /tmp/new/usr/bin/gatewayd check --config /etc/tiegate/gateway.toml
sudo apt install ./tiegate_<version>_<arch>.deb
systemctl status tiegate
```

Partners are connected again by themselves. To go back, install the older package
with `sudo apt install --allow-downgrades ./tiegate_<old>_<arch>.deb`.

**Remove:** `sudo apt remove tiegate`, or `apt purge`, keeps `/etc/tiegate`,
`/etc/tiegate-ui`, `/var/lib/tiegate`, `/var/lib/tiegate-ui`,
`/var/lib/tiegate-exchange` and the users. Captures and earlier versions there
hold partner data and are no longer removed by age. To take a host out of use,
remove the five folders by hand.

## 9. Configuration UI

`tiegate-ui` serves web pages over HTTPS that show and change the configuration
and have the running gateway take it over. It is a service of its own: the gateway runs without
it, and stopping it changes nothing.

| Role | May |
|---|---|
| `viewer` | See the partners, points, outputs, refused client certificates, the two files, their earlier versions and whether the gateway runs |
| `editor` | Also change partners, points and outputs, check and apply them, roll back to an earlier version, and trust a client certificate |

### Set it up

Let the UI write the configuration and the point list, and nothing else. It runs
as the user `tiegate-ui`, which is not in the group `tiegate` and so reads no
private key of the gateway. Keep the keys as section 1 says, `root:tiegate`.

The two files move into a folder of their own, which the group `tiegate-config`
may write; links keep them at their old places. With `gateway.toml` and
`points.csv` in `/etc/tiegate`:

```sh
cd /etc/tiegate
sudo chgrp tiegate-config .            # the UI may look in, not write
sudo install -d -o root -g tiegate-config -m 2770 ui
sudo mv gateway.toml points.csv ui/
sudo ln -s ui/gateway.toml ui/points.csv .
sudo chgrp tiegate-config ui/gateway.toml ui/points.csv
sudo chmod 640 ui/gateway.toml ui/points.csv
sudo -u tiegate gatewayd check --config /etc/tiegate/gateway.toml   # still readable
```

From now on edit `/etc/tiegate/ui/gateway.toml` and `ui/points.csv`: `sudoedit`
does not follow the links. Paths in the configuration stay relative to
`/etc/tiegate`.

Then its settings and certificate. Every setting is explained in the example.
The certificate has to name the host in the address the browser is given.

```sh
sudo cp /usr/share/tiegate/ui.example.toml /etc/tiegate-ui/ui.toml
cd /etc/tiegate-ui
sudo openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -days 397 -subj /CN=gateway.example -addext 'subjectAltName=DNS:gateway.example' \
    -keyout ui.key -out ui.pem
sudo chmod 640 ui.key
```

Add the users. The password is asked for and has at least 12 characters.

```sh
sudo tiegate-ui user add alice --role editor
sudo tiegate-ui user add bob --role viewer
sudo tiegate-ui user list
sudo tiegate-ui user password alice   # another password
sudo tiegate-ui user remove bob
```

```sh
sudo systemctl enable --now tiegate-ui
journalctl -u tiegate-ui -f           # who signed in, and what they asked for
```

As installed it serves `https://127.0.0.1:8443`, which only the host itself
reaches. To reach it from elsewhere, set `listen` to an address of the host in
`ui.toml`, restart the service and let the firewall admit only those who may
configure the gateway.

A change of the users takes effect at once. A change of `ui.toml` or of the
certificate needs `sudo systemctl restart tiegate-ui`, which signs everybody
out. A sign-in also ends after `session_idle_min` without a request and after 12
hours. After a few wrong passwords from one address, each further try has to wait
longer, up to 5 minutes.

### Change the configuration

**Partners** and **Outputs** have forms for what a partner and the two outputs
need. A setting with a default shows it and stays out of the file as long as
nobody gives it another value. Certificates and keys are entered as paths; the UI
neither shows nor takes what a key holds. Comments, and whatever the forms do not
cover, stay in `gateway.toml` as they are.

"Save" keeps a change aside, for your user only, until you apply it. Changes not
yet applied are lost when the service restarts.

### Check and apply

**Check and apply**, on the overview, shows what your changes would do before
anything is touched:

- what is wrong, all at once and as `gatewayd check` says it; a message that can
  be traced to a form or a point leads there,
- which connections would be set up anew (the table in section 4),
- the lines of the two files that change, compared with what the gateway runs.

The same page applies what you have edited by hand and not yet reloaded. A
configuration with errors cannot be applied.

**Apply** keeps a copy of the old files, replaces both and has the gateway take
them over, as `sudo gatewayd reload` does. The page says how it went:

| The page says | What has happened |
|---|---|
| Applied | The gateway runs the new files |
| Saved, not applied | The gateway does not run. It takes the files when it starts |
| Not applied | The gateway could not take them and runs as before. The old files are back and your changes are still there. Where a file was changed by somebody else in that moment, it is left as it is and the page names it; where you applied an edit made by hand, nothing was written and the edit is still in the file |
| No answer yet | The files are written and left so; the gateway has not said what it made of them. Look at the overview and `journalctl -u tiegate` |

Where somebody else, by hand or in the UI, has changed the files since you began,
your changes are not written over theirs: you are shown what they changed, and
you discard yours and make them again. Nor is a point list written over that
`gateway.toml` does not name yet, unless it holds the same: the page names it.
While the gateway does not run, the UI cannot check the certificates and keys it
may not read.

### Roll back

**Versions** lists the two files as they were before each apply: the last 20,
with when they were replaced and by whom. Older ones are deleted. "Show" lists
what rolling back would change; "Roll back to this" takes that version as your
change, which you check and apply like any other. Both files are restored as
they were, byte for byte. A version holds the two files only, not the
certificates and keys they name.

Every apply and rollback goes into the log with the user, the time and the lines
that changed: of `gateway.toml` at most 100, of the point list at most 20, and
never all of the list. What follows `key =`, and any line that speaks of a
password, secret or token, is not logged.

```sh
journalctl -u tiegate-ui | grep -E 'applied a configuration|rolled back|changed'
```

The versions are in `/var/lib/tiegate-ui/versions`, which only the UI and root
can read (`state` in `ui.toml`).

**OPC UA clients** lists the certificates the server has refused. Compare the
thumbprint with the one the client's operator reads out, then "Trust": the gateway
moves the certificate into `pki/trusted`, and the client can connect without a
restart. Where the folder of the refused ones is full (200 files), the page says
so: empty `pki/rejected` and have the client connect again.

### Points

**Points** shows one point per line: what it is at the partner, and what it is
called in OPC UA and MQTT. Search by part of a name, a domain or a topic, and
filter by partner, domain, type and output. A page shows 1000 points. A change
under "Change" applies to the ticked points or to all that match the filter, and
the name of a point leads to its own form.

A change after which a topic stops, or carries another point (another name or
topic, MQTT off, a point removed), is shown with the topics and asked about
first. A change that would give the gateway a point list it refuses (an unknown
partner or type, a topic used twice and the like) is not taken, and the points
are named.

Points are added one at a time, or:

- **From a CSV file** with the columns of the point list. You are shown which
  points are new and which differ from those in the list, and choose what to take
  from the file. Nothing is removed. The file is UTF-8; of a point that is in it
  twice the first row counts.
- **From the names of a partner**, which the gateway reads each time it connects.
  The UI opens no connection of its own. For a new partner, set it up, apply,
  and add the points once it is connected.
  The type is not told by the name list: choose it when you add them.

A point of the list that the partner does not list is marked "the partner does not
have it" and stays in the list. As everywhere, "Save" keeps a change aside until
you apply it.
