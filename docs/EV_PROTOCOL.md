# EV charger (gun) serial protocol

What the vendor app sends to the built-in EV charger, where each fact comes
from, and what our driver does with it.

**The charger has been fully exercised on the real unit (2026-12-08).** Two
runs: (1) the vendor app, cold under the bridge with its cloud blocked, opened
`/dev/ttyCH9344USB4` and exchanged frames with the gun — a pty tap
(`bucket/ev-session/capture-20261208/`, `evtee.c`) logged handshake, state,
max-current, error and the periodic stop; cable in, no car. (2) A car was then
plugged in and charged **through our direct gun control** (set current, then
start — see "How to actually start charging"). The six measurement records are
now decoded: alternating phase voltage/current as big-endian float32, ~228 V
and ~6 A per phase, ~4.0 kW at 6 A. Everything below except the cloud-driven
EV-mode command is confirmed on hardware.

> **The gun needs an enable handshake we don't yet send (2026-12-08, later).**
> After the cabinet was closed and the car unplugged/re-plugged, the gun
> stopped answering USB4 — reads and writes time out — while the port,
> `con_power`, and the CH9344 are all fine. Vendor-app strings show why:
> before charging, the app performs an **EV-gun `Hello` + `LightMode`
> ("say hello" / `EVGun SetLightMode`)** step, and that step goes through the
> **sidecar MCU** (`p.Hermes.LInControl`, `SidecarSetLightMode`,
> `(*hermes).SidecarReadEVLightMode`, `httpBasedSidecar`), **not** the USB4
> serial link. There is even a `redlightworkaround` package tying into the gun
> LED. The USB4 serial protocol we decode is only the *data/poll* layer; the
> gun only answers it once the sidecar has done Hello/SetLightMode. On this
> unit the sidecar/Bmtp link is dead (ISSUES 3), so we cannot re-send the
> enable after a gun reset — which is why it worked today only while the gun
> was still in the state the vendor stack had put it in. Until we replicate
> Hello/SetLightMode (via a revived sidecar, or by finding it is *also*
> accepted on USB4), EV charging cannot be brought up from a fresh gun reset.
>
> **Reconciliation with `EMALDO_EV_GUN_PROTOCOL.md` (second RE, v2.36.8).**
> That analysis calls the gun a plain Modbus-RTU slave and says the "Hello" is
> just the `0x34`/`0x35` identity reads — no crypto, no MCU pairing. It also
> notes the gun shares the inverter's peripheral bus via `perispy.EvGunSpy`.
> That fits everything: the serial data layer is plain Modbus (we do it), but
> on this unit the gun's line is reached through a peripheral multiplexer
> (`perispy`) and its state was left enabled by the vendor stack. A cabinet
> power-cycle likely reset that mux/gun state, and nothing in our driver
> re-establishes it. The emulator capture also shows the app sends the MCU
> `0x1003` then `0xFF11` at boot (see ISSUES 3) — `0xFF11` is a boot-time EV/
> subsystem command; whether replaying it (or `perispy` arbitration) is what
> re-enables the gun is the open question to test next.

> **The gun is kept enabled by a continuous MCU control loop, not a one-time
> boot handshake (2026-12-08, emulator capture).** The vendor app sends the
> MCU `0x0008` (`EvGunControl`, 4 zero bytes), `0xFF11` (no data) and `0x0006`
> (`07 01 04 00`) **every few seconds**, continuously — see
> `bucket/` bespoke run `/sandbox/fake_mcu.log`. `0xFF11` is also the very
> first frame at boot. This loop is what enables the EV gun; our driver only
> *reads* the MCU (`read_snapshot`), it never sends `0x0008`/`0xFF11`, so when
> the MCU stops (which it does — it hangs) the gun goes dark and nothing
> re-enables it. **Fix:** run the same control loop from our driver, starting
> at boot to catch the brief window the sidecar answers. The gun does not need
> a secret handshake — it needs this enable stream.

## Status at a glance

| Fact | Basis |
|---|---|
| Request frames, every type | Captured from the vendor app in the emulator; identical constants in v2.35.7 and v2.36.8; and the set-current/start/stop/read frames exercised on the real unit |
| CRC order, slave address, baud rate | Captured, read from the vendor binary, and exercised on the real unit (9600 8N1, slave 1, CRC high byte first) |
| Reply framing rules | Read from the vendor app's parser; matched by real replies |
| Handshake replies (serial, firmware) | **Confirmed**: firmware `V2.2.4.240311`, serial `V1205203_2346` |
| State / max-current / error replies | **Confirmed on the real gun** (idle `0x00`, ready `0x02`, transient `0x04`) |
| Start command + write ACK | **Confirmed**: set current → state `0x02`, then start `0x10 00 30` ACKs `ff ff` and the car charges |
| Measurement records (`0x00`..`0x05`) | **Confirmed**: V/I/V/I/V/I per phase, big-endian float32 |
| Live 3-phase charging | **Confirmed**: ~228 V, ~6 A/phase, ~4.0 kW; independent of the (dead) MCU |

## Port

- **Device:** `/dev/ttyCH9344USB4`, the path the vendor app configures for the
  charger. After the CH9344 adapter re-enumerates the number can change
  (`DRIVER_OPERATION.md`), so check the node exists.
- **Line:** 9600 baud, 8N1. The vendor app opens the meter and the charger
  with the same constant (`0x2580`).
- **Slave address:** 1 in every frame seen.
- **A standard Modbus request has never been answered.** The likely reason is
  the reversed CRC byte order (below), which makes a normal master's frame
  invalid for the charger; this was not tested on the hardware.

## Frame format

A frame is a payload followed by a CRC-16 (the Modbus polynomial
`0xA001`, start value `0xFFFF`), computed over the payload.

**The CRC is sent high byte first.** On the inverter and meter ports the low
byte goes first, as Modbus RTU requires. Example: for `01 04 00 34` the
Modbus wire order would be `41 ce`; the charger receives `ce 41`.

Requests use function codes 3, 4 and 0x10 but are not standard Modbus
requests: the register count is omitted or replaced.

## Requests

Payloads and complete frames, including the checksum. "Captured" means seen on
the wire from the vendor app. "Binary only" means read from the app's code
and never sent by the app in the emulator.

| Purpose | Payload | Frame | Basis |
|---|---|---|---|
| Read serial number record | `01 04 00 34` | `01 04 00 34 ce 41` | Captured |
| Read firmware version record | `01 04 00 35` | `01 04 00 35 0e 80` | Captured |
| Read state | `01 04 00 0a` | `01 04 00 0a 1e c0` | Captured |
| Read status block | `01 04 00 06` | `01 04 00 06 1b c0` | Captured |
| Read measurement records | `01 04 00 rr` | see below | Captured |
| Read maximum charging current | `01 03 00 32 00 00` | `01 03 00 32 00 00 05 e4` | Captured |
| Read error word | `01 04 00 09` | `01 04 00 09 1f 80` | Captured |
| Stop charging | `01 10 00 31 00 01` | `01 10 00 31 00 01 06 50` | Captured |
| Start charging | `01 10 00 30 00 01` | `01 10 00 30 00 01 c6 01` | Binary only |
| Set maximum charging current | `01 03 00 32 01 aa` | 12 A: `01 03 00 32 01 0c 90 e5` | Binary only |

Measurement records. The app reads them in this order in every cycle:

| Record | Frame |
|---|---|
| `00` | `01 04 00 00 19 40` |
| `03` | `01 04 00 03 18 00` |
| `01` | `01 04 00 01 d9 81` |
| `04` | `01 04 00 04 da 41` |
| `02` | `01 04 00 02 d8 c1` |
| `05` | `01 04 00 05 1a 80` |

In the set-current command `aa` is the current in whole amperes. The app
accepts 6 to 16; 16 A gives `01 03 00 32 01 10 59 e4`.

## Replies

The rules below come from the vendor app's receive routine; the framing is
confirmed by the 2026-12-08 real-unit capture.

- **Normal reply:** slave, function, byte count, data, CRC. The app treats the
  reply as complete when its total length is byte count + 5.
- **Exception:** 5 bytes with the function code plus `0x80`.
- **Writes:** the stop, start and set-current requests are answered by a frame
  of 8 bytes, which is what an echo of the request would be. The app treats an
  8-byte reply whose fifth byte is `0xff` as a failure for start and stop.
- **CRC:** checked on every reply, high byte first.

Real replies seen on the gun (idle, cable in, no car):

| Request | Reply | Meaning |
|---|---|---|
| `01 04 00 34` (firmware) | `01 04 0d 56 32 2e 32 2e 34 2e 32 34 30 33 31 31 7b be` | 13 bytes ASCII `V2.2.4.240311` |
| `01 04 00 35` (serial) | `01 04 0d 56 31 32 30 35 32 30 33 5f 32 33 34 36 cc d7` | 13 bytes ASCII `V1205203_2346` |
| `01 04 00 0a` (state) | `01 04 01 00` | state byte `0x00` (idle, no car) |
| `01 03 00 32 00 00` (max current) | `01 03 01 10` | `0x10` = 16 A |
| `01 04 00 09` (error) | `01 04 01 00` | error word `0x00` (no fault) |
| `01 10 00 31 00 01` (stop) | `01 10 00 31 ff ff 76 90` | ACK; fifth byte `0xff` = not-charging/refused-idle |

Note the byte-count byte: a 13-char text record is `0x0d`; the state/error
records carry a single byte (`0x01`); max-current carries one (`0x01`).

Lengths and checks the app applies before using a reply:

| Request | What the app requires |
|---|---|
| State (`0x0a`) | More than 3 bytes in total; the first data byte must be `0x02`, otherwise the read cycle stops there |
| Status block (`0x06`) | More than 7 bytes in total |
| Measurements (`0x00`..`0x05`) | 4 data bytes each, taken as one 32-bit value |
| Error word (`0x09`) | First two bytes compared against a constant |
| Maximum current (`0x32`) | At least 4 bytes; the first data byte is used |
| Serial and version (`0x34`, `0x35`) | At least 16 bytes; 13 data bytes are copied and a carriage return appended |

## What the records mean

Confirmed on the real gun where noted; the rest is from the vendor code.

| Record | Vendor code names | Known |
|---|---|---|
| `0x0a` | state | `0x00` idle (cable in, no car); `0x02` ready (current set, gun able to charge); `0x04` seen transiently during a start. `0x02` is required for the app to continue its cycle |
| `0x06` | status block | A 4-byte word (e.g. `3b 37 99 7e`, `3d 53 cb a7`). Reads as a small float (~0.003–0.07) but the meaning is not decoded; not volts/amps |
| `0x00`,`0x02`,`0x04` | `getVC` (phase voltages) | **Real: IEEE-754 float32, big-endian, volts.** e.g. `43 66 7e 1b` = 230.49 V. These are L1/L2/L3 **line voltages** (~228–230 V in a live session) |
| `0x01`,`0x03`,`0x05` | `getVC` (phase currents) | **Real: IEEE-754 float32, big-endian, amperes.** e.g. `40 be f2 a5` = 5.97 A. These are the L1/L2/L3 **charging currents** (≈0 idle, ≈6 A while charging at 6 A) |
| `0x09` | error | **Real: `0x00` = no fault.** A single byte on this gun; the app sets its own error `0x800` when it does not match |
| `0x34` | **firmware version** | **Real: `V2.2.4.240311`** (13 chars) |
| `0x35` | **serial number** | **Real: `V1205203_2346`** (13 chars) |
| `0x32` | maximum charging current | **Real: 16 A** (`0x10`) when not set; reads back the value last written (6 A after `--ev-set-current 6`). Amperes, 6 to 16 |

**Decoded measurement layout (confirmed by a live 3‑phase charging session,
2026‑12‑08):** the six records alternate voltage/current per phase —
`0x00`=V1, `0x01`=I1, `0x02`=V2, `0x03`=I2, `0x04`=V3, `0x05`=I3 — each a
big‑endian float32. A charged sample: V1=228.5 I1=5.95, V2=228.4 I2=5.83,
V3=228.4 I3=5.86 → **~4.0 kW three‑phase**. Idle (no car): voltages still
~230 V, currents ~0. So total charging power = Σ(V·I) over the three phases,
and the per‑phase current is directly the amps the car is drawing.

## How to actually start charging (confirmed on hardware)

**Prerequisite — power the gun:** the EV-gun board is powered by the inverter
**AC output**, enabled with Modbus FC16 `0x0FD3 = 1` (`ToggleAlternatingCurrent`)
to each inverter over RS485. This is *not* the MCU sysfs `inverter_*` run switch:
without `0x0FD3=1` the gun board has no AC and never answers on USB4 (all reads
time out). The driver writes it automatically when an EV session wakes
(`bus::enable_ac_output_all`, after joelagrell's fork), and because sleep is a
held signal the inverters auto-wake ~15–20 s after it is released.

The vendor app on this unit will **not** start a session on its own — it waits
for an EV‑mode command from the cloud (see `0x29`/`0x31` in `PROTOCOL.md`).
On our dead‑cloud box the direct sequence that works against the gun is:

1. **Set the current** (`01 03 00 32 01 <amps>`, 6–16 A) — this is what moves
   the gun from state `0x00` to `0x02` (ready). Without it the start is
   ignored.
2. **Start** (`01 10 00 30 00 01`). The gun ACKs the write with
   `01 10 00 30 ff ff <crc>`. **The `ff ff` is the normal write‑ACK, not a
   refusal** — the same `ff ff` the stop returns — and the car begins drawing
   current within a few seconds. (This was misread as "refused" before the
   first live session.)
3. Watch `0x0a`/the measurement records: currents rise from ~0 to the set
   value and power flows. State may sit at `0x02` while charging; `0x04` is
   seen transiently around the start.

Stop is `01 10 00 31 00 01`. `con_power` stayed `1` and the MCU link stayed
dead throughout the working session, so **EV charging does not depend on the
MCU** on this unit.

## What the vendor app does

From decompiling v2.35.3, watching it in the emulator, and the 2026-12-08
real-unit capture.

- **The app's hardware layer opens the gun port at start-up** in every run
  where the inverter and meter ports were also present. It does this before
  any traffic on the MCU link. With only the gun port present it did not open
  the port within a minute.
- **Gun polling is switched on for the Power Core model.** The same check has
  a second condition that was not decoded.
- **The first two requests are the handshake**, sent once at start-up:
  `01 04 00 34` (firmware) then `01 04 00 35` (serial). Real unit 2026-12-08:
  it ran the handshake twice, ~6 s apart, then settled into the read cycle.
  While the handshake fails the app repeats it about every 6 seconds and sends
  nothing else.
- **Idle cycle (real unit, cable in, no car):** about every 0.5 s the app reads
  state (`0x0a`), max current (`0x32`) and error (`0x09`) only. The status
  block (`0x06`) and the six measurement records (`0x00`..`0x05`) were **not**
  polled while idle — they appear to be read only once a car/session is
  present. (The emulator capture, whose stand-in answered the full set, showed
  the longer cycle; the real idle gun gets the short one.)
- **The app sends a stop-charging command repeatedly** — on the real unit about
  every 2 s, interleaved in the idle cycle. The gun ACKs it with `ff ff` (the
  write-ACK, not a fault). It never sent a start command on its own, because
  the start is gated on an **EV-mode command from the cloud** (the phone app's
  `0x29`/`0x31`), which a dead-cloud box never receives. That is why the car
  sat "initializing" under the vendor app and only charged once we drove the
  gun directly.
- **A gate runs before each gun read.** It checks that the inverters are
  healthy, that the app has not shut the charger down, and its own last gun
  status. In the emulator the gun traffic only appeared when the inverter and
  meter ports were also answering. On the real unit the gun is polled even
  though the inverter block times out, so the real gate is looser than the
  emulator's.
- **The app opens `/dev/ttyCH9344USB4` directly** at 9600 8N1 (confirmed: the
  port's termios while the app held it was 9600 baud). It opens USB0..USB4
  together; USB4 is the gun.
- **LEDs:** the app has code for red and green light modes on the gun; the
  kernel exposes them as `ev_red` and `ev_green` (`REGISTERS.md`). The logic
  was not decoded.

## MCU side

The app also talks about the charger over the housekeeping MCU link. These
frames were seen from the app in the emulator:

| Command | Payload sent by the app | Note |
|---|---|---|
| `0x100A` ReadEvGunStatus | none | The reply is 4 bytes: operating status, light status, error word (`app/src/mcu_proto.rs`) |
| `0x0008` | `00000000` | Four zero bytes; the vendor SDK has an EV control command |
| `0xFF11` | none | Unknown |
| `0x1012` | `0101ae0f` | Inverter register `0x0FAE` read through the MCU bridge |

The MCU's error and power reports carry EV fields (`GlobalErr.ev_gun`, an
`ev_gun` field in the input and output power reports). On this unit the
inverter telemetry has never shown the gun-present flag set.

Whether the MCU or the inverter stage must be switched on before the charger
delivers power is not known. The vendor SDK has no session setup: it opens the
port and sends requests, so a silent link is not explained by a missing
handshake on the caller's side.

## Vendor app versions

| Version | Frame building | Note |
|---|---|---|
| v2.35.3 | Captured | The version in the emulator image |
| v2.35.7 | Same constants, 94–97% identical instruction order | None |
| v2.36.8 | Same constants | Current vendor release, archived 2026-12-08; not run in the emulator |

In v2.36.8 the frame transmitter, the gun constructor, the hello routine and
the read gate changed in size. The transmitter keeps the same CRC handling
and reply checks, and the read gate checks the same conditions.

## Driver implementation

`app/src/ev.rs` holds the client (frames, parser, serial exchange);
`app/src/ev_ctrl.rs` runs the session controller. Everything is off by
default (`hardware.ev_enabled`). The read path has run against the real gun
(2026-12-08, idle); the start path and the measurement records have not.

```json
"hardware": {
  "ev_enabled": false,
  "ev_port": "/dev/ttyCH9344USB4",
  "ev_baud": 9600,
  "ev_timeout_ms": 400,
  "ev_poll_interval_secs": 6,
  "ev_auto": false,
  "ev_voltage_v": 230,
  "ev_phases": 1,
  "ev_max_grid_import_w": 0,
  "ev_window": "",
  "ev_require_inverters": true
}
```

- **`ev_enabled`** turns everything on. Without it the commands refuse with
  exit code 2.
- **The controller owns the port in one thread**: it reads identity and
  status every `ev_poll_interval_secs` and publishes the result as `ev` in
  the telemetry state; commands are serviced between ticks; port access is
  serialized with a lock file (`<state dir>/ev-gun.lock`) shared with the
  CLI commands.
- **Reads tolerate an idle gun.** Identity reads firmware (`0x34`) then serial
  (`0x35`); status always reads state (`0x0a`), max current (`0x32`) and error
  (`0x09`), and reads the status block (`0x06`) and measurement records
  (`0x00`..`0x05`) best-effort — on an idle gun (cable in, no car) those time
  out and are simply absent. A healthy idle charger therefore probes clean
  (state `0x00`, max current in A, error `0`); `ev.ready` is true when the gun
  reports the active state `0x02`. `ev.state` is `0x00` idle, `0x02` ready,
  `0x04` transient around a start.
- **Charging power is measured from the gun.** `GunStatus::power_w()` sums
  V·I over the three measurement-record phases (big-endian f32) and is
  published as `ev.charging_w` (≈0 idle, ~4000 at 6 A three-phase). Wiring it
  into `vehicle_w` (load calc + the planner's `ev_no_discharge`) is the next
  step and needs a live check so the load is not double-counted.
- **Session model:** a start sets the current first (this moves the gun to
  state `0x02`) and then starts charging; a session ends on the stop command,
  on the watchdog (the charger misses three consecutive reads while a session
  is active), or on an interlock. Charging is now confirmable from the
  measurement records (currents rise, `ev.charging_w` > 0); `session` still
  reflects what we commanded plus transport health.
- **The car's charge limit is not in the protocol.** A car stops at its own
  SOC/kWh target, which it keeps to itself (it is negotiated at the CP/ISO‑15118
  level, not exposed as a record). The gun only shows the phase currents
  falling to ~0. The controller treats "commanded current but drew < 0.2 kW for
  two ticks, after a 30 s start‑ramp grace" as **charge complete** and ends the
  session cleanly. It cannot read or command the car's target.
- **Interlocks:** every start is refused while the vendor app is running.
  With `ev_require_inverters` on, starts are refused and active sessions
  stopped while the inverters are unhealthy (the vendor app checks the same
  thing). With `ev_max_grid_import_w` set, starts are refused and sessions
  stopped while the grid imports more than the limit; this needs the
  b-sensor. Auto starts are additionally restricted to `ev_window` (local
  time, `HH:MM-HH:MM`, overnight ranges allowed). Manual starts skip the
  window but not the rest.
- **Main-fuse protection (`policy.fuse_guard`, `main_fuse_a` 0 = off).** The
  same main fuse guard as the battery charge guard caps the house load plus
  the EV (Sweden is often 16 A; the charger tops out at 16 A anyway). The
  limiter uses the headroom
  `fuse_w − (grid.net_w − ev.charging_w)` (grid import already includes the
  EV's own draw), converts it to amperes, and: in **auto** mode caps the
  tracked current to it; in **manual** mode sets the running current every
  poll to `min(requested, headroom)` — down when the house load rises, back
  up to the requested current when it drops — and stops when the headroom
  is below the 6 A minimum; and the start gate refuses (and the watchdog
  stops) a session when the house alone is already at the fuse. Requires the
  b-sensor (grid meter) reading.
- **Safety margin (`policy.fuse_guard.limit_percent`, default 80 %).** The
  fuse reaction has a lag: the grid meter updates a few seconds apart and the
  car ramps its current down over a few seconds. A sudden house load that
  lands in that gap can briefly push the total over the fuse before the next
  throttle takes effect (seen live: a 12 A fuse transiently hit ~13.8 A/phase).
  The one fuse-guard limit keeps the EV at `main_fuse_a × limit_percent`, so
  that transient fits under the fuse (16 A × 80 % = 12.8 A). Lower the
  percentage for more margin; 100 % removes it. The fuse type matters: a
  thermal plug fuse tolerates a several-second overload without blowing, so
  the brief transient during a big step is not itself a hazard — the limiter
  guarantees the *sustained* current stays under the chosen share of the fuse.
  (The optional transient battery assist uses the same guard limit.)
- **Auto mode** (`ev_auto`): charges with the measured grid surplus, at
  `floor(surplus / (voltage × phases))` amperes clamped to 6–16 A **and capped
  by the fuse headroom**, and stops after two consecutive ticks below the 6 A
  minimum. Surplus tracking adjusts the current as the surplus moves. Manual
  sessions are never auto-stopped for surplus reasons (but are still subject
  to the fuse limiter above).
- **User paths:**
  - CLI: `lce --ev-probe`, `lce --ev-start`, `lce --ev-stop`,
    `lce --ev-set-current A`. The write commands respect `--read-only` and
    `control.writes_enabled`.
  - Web: `GET /api/v1/ev`, and `POST /api/v1/ev` with
    `{"cmd": "start"|"stop"|"current"|"mode", "amps": N}`.
  - MQTT: `cmd/ev_start`, `cmd/ev_stop`, `cmd/ev_set_current`,
    `cmd/ev_mode`, `cmd/ev_switch` with answers on `resp/<cmd>`. Home
    Assistant entities appear once the charger answers: a sensor, a charging
    switch, a current number and an auto/manual mode select.
- **Journal:** every command — CLI, web, MQTT, auto and watchdog — lands in
  `writes.log` exactly like the inverter writes.
- **No web UI tile yet**; the API and the MQTT entities are the interface
  until the charger has been validated on hardware.

Testing so far: unit tests for every frame, the parser, the window parser,
the gates and the surplus math; an exchange test against a fake charger on a
pseudo-terminal; and a run of the CLI against a Python stand-in on the host.
No hardware.

## Reproducing the capture in the emulator

The vendor app only drives the gun when stand-ins answer on the inverter and
meter ports as well as the gun port. A gun stand-in has to answer with the
checksum high byte first, and both identity records must be exactly as long as
their byte count says; with a wrong record length the app repeats the
handshake forever.

The capture of 2026-12-08 and the stand-in script are in
`bucket/ev-session/emu-capture/`, which is not part of the repository.

## Open points

Listed with what would unblock them in `ISSUES.md` #1.
