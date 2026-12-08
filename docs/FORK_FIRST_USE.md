# First use of this fork

For someone who already runs the
[original project](https://github.com/johanneswilm/local-control-for-emaldo)
on a Power Core and wants to switch to this fork.

This software controls real battery hardware. Read the whole page first.

## Check that the fork suits you

- **Driver role only.** Do not use it if you run the bridge role: the new fuse
  guard has no grid meter there and would block charging.
- **Three phases, Power Core 2.0.** The fuse guard assumes one inverter per
  phase.
- **Based on release v0.14.0.** Later changes on the original `main` are not
  included, among them emergency recharge, planner settings, `lce cmd` and
  `lce evtap`.
- **Not yet installed on a battery.** The new functions pass their tests and a
  short read-only run of an earlier build was made on one unit, but nobody has
  run this version in control of a battery.

## What behaves differently

| Change | What you may notice |
| --- | --- |
| Hard limits | No discharging at 10 %, no charging at 95 % or above |
| Balancing charge | The periodic charge to 100 % is off while the maximum is below 99 % |
| Fuse guard | Always on (default 16 A fuse, 80 %); no fresh meter data means no charging |
| Power | Capped at 10000 W; a limit of `0` ("no limit") now means 10000 W |
| Raw register writes | Only the power registers are accepted |
| Version | Reports 0.14.1 |

See [Driver operation](DRIVER_OPERATION.md) for the details.

## 1. Get the code

Access is read-only, through an SSH key made for this repository. On your
computer:

    ssh-keygen -t ed25519 -f ~/.ssh/lce_readonly -C lce-readonly

Send the repository owner the **public** file, `~/.ssh/lce_readonly.pub`. Keep
the other file to yourself. A key already added to a GitHub account cannot be
used, so make a new one.

When the owner has added it, clone the `gui` branch (the changes are not on
`main`):

    git clone -b gui -c core.sshCommand="ssh -i ~/.ssh/lce_readonly -o IdentitiesOnly=yes" git@github.com:klaparp/local-control-for-emaldo.git
    cd local-control-for-emaldo/app

Later, `git pull` in that folder fetches new changes.

Build tools (Debian or Ubuntu, with [Rust](https://rustup.rs) installed):

    sudo apt install build-essential gcc-arm-linux-gnueabihf
    rustup target add armv7-unknown-linux-gnueabihf

    cargo test --locked
    cargo build --release --locked --target armv7-unknown-linux-gnueabihf

## 2. Back up the battery

`battery` below stands for your SSH name for the module (see
[Access](ACCESS.md)).

    ssh battery
    cd /root/emaldo-local
    mkdir -m 700 backups/before-fork
    cp -a lce config.json state backups/before-fork/
    cp -a /etc/systemd/system/lce*.service backups/before-fork/

The config and state hold passwords and keys. Keep them on the battery.

## 3. Prepare the settings

Edit `/root/emaldo-local/config.json`, inside the `driver` section:

- `control.power_scale` must be **1**. The original default of 10 makes the
  battery run at a tenth of the requested power (see [Registers](REGISTERS.md)).
- `policy.charge_limit_w` and `policy.discharge_limit_w`: at most 10000.
- Add your main fuse size to `policy`, in amperes per phase:

      "fuse_guard": { "enabled": true, "main_fuse_a": 20, "limit_percent": 80 }

  **If your fuses are smaller than 16 A you must set this**, because the
  default is higher than your fuses.

Then create `/root/emaldo-local/hardlimits.json` with your own values. All
five keys are required, and a mistake in the file blocks the battery:

    {
      "min_soc_percent": 10,
      "max_soc_percent": 95,
      "max_fuse_load_percent": 90,
      "max_main_fuse_a": 20,
      "max_power_w": 10000
    }

Set `max_main_fuse_a` to your real fuse size. Without the file these defaults
are created on first start.

## 4. Try it read-only

This pauses battery control. Do it when that is acceptable.

On your computer, from `app/`:

    scp target/armv7-unknown-linux-gnueabihf/release/local-control-for-emaldo battery:/root/emaldo-local/lce.trial

On the battery, make a separate copy of the settings so the trial cannot change
yours:

    cd /root/emaldo-local
    mkdir -m 700 trial
    cp -a config.json hardlimits.json trial/

In `trial/config.json` set `control.writes_enabled` to `false` and
`mqtt.broker_url` to `""`. Then:

    systemctl stop lce-driver
    ./lce.trial driver --read-only --config /root/emaldo-local/trial/config.json

Open `https://<battery-address>:4443/`, log in with your usual password and
check that the grid meter shows values, the battery level is right and the log
has no errors. Do not leave this running unattended. Stop it with Ctrl-C and
restore control:

    systemctl start lce-driver

Remove `trial/` and `lce.trial` when you are done; the folder holds a copy of
your passwords.

## 5. Install

From `app/` on your computer:

    ./deploy/deploy.sh battery --install

Never add `--identity`. The script keeps your `config.json`, restarts the role
that was running and keeps the previous program in `backups/`.

Afterwards:

- `systemctl is-active lce-driver` should print `active`.
- Open the web page and check **Settings**: hard limits and fuse size.
- Watch the first charge: the power should match the plan, and the fuse status
  on the **Plan** page should show meter data.

## Roll back

    cp /root/emaldo-local/backups/before-fork/lce /root/emaldo-local/lce
    cp /root/emaldo-local/backups/before-fork/config.json /root/emaldo-local/config.json
    systemctl restart lce-driver

Restoring the old config also restores its `power_scale`. The original program
ignores `hardlimits.json`.

## Optional

- **External SolarEdge inverter:** Settings → External solar inverter. Enable
  Modbus TCP on the inverter first. The reading is shown on Settings only and
  is not yet part of the house load or the plan.
- **Update button:** for the repository owner only. A read-only SSH key gives no
  access to releases, so update with `git pull` and step 5 instead.
