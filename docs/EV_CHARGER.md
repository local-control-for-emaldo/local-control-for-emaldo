# Car charger over OCPP

The driver can run one OCPP 1.6J charge point (Zaptec Go, Go 2 or Pro, or another
OCPP 1.6J wallbox). The driver is the central system: the charger connects to it
over WebSocket on the LAN.

## Setup

1. In Settings or the Overview card "Car charger", tick **Use the car charger**.
   The listener starts on port **8887** (change it under "Charge point connection";
   a restart is needed after a change).
2. Point the charger's OCPP server at the driver's address and that port, as
   `ws://<driver-ip>:8887/<any-id>`, protocol `ocpp1.6`.
3. Optional: set a password under "Charge point connection". The charger sends it as
   HTTP Basic auth (OCPP security profile 1). Without a password, any device on the
   LAN can start and stop charging.

Zaptec (per Zaptec's documentation, to be checked with Zaptec for your unit):
- Zaptec Go needs OCPP-capable firmware, unlocked by a support ticket with the serial number.
  Go EU from firmware 2.4.2.4; Go 2 documents smart charging from 3.2.1.0.
- Zaptec Pro needs box-level OCPP firmware 7.5.4.0 or later.

## What the driver does

Every 5 seconds it decides, from the main meter and the battery (`ev_control.rs`):

- **Pause charging**: stops the running charge and holds the car until resumed. Resume
  starts it again if the car is still plugged in and there is room.
- **Priority**: "Battery first" gives the car what the battery's grid charging leaves;
  "Car first" gives the car the room and the fuse guard cuts the battery back.
- **Charge speed**: the car's current limit, 6 to 32 A, sent as a charging profile
  (`TxDefaultProfile`, unit A).
- **Main fuse watch**: the car is limited to the room under the fuse guard's limit,
  and stops at once if any phase is over that limit or the meter reading is stale.
- **Charge from battery discharge** (off by default): while the battery is supplying
  the house, the car waits unless this is ticked.

Below 6 A there is no charge.

## Limits

- The car is not balanced per phase. The room is the total under the fuse limit;
  a phase over its limit stops the car at the next meter reading (5 s).
- A charger that does not report `Power.Active.Import` gives the car a power of 0 W,
  so the room is overestimated. Zaptec Go sends it.
- Charging profiles on Zaptec Go are documented for the Go 2 and by evcc; the
  documentation does not give the unit for the Go. Check the first charge.
- Not tested on hardware yet.
