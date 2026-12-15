# DDC/CI input switching ("KVM chord") spike — 2026-12-15, host-a

FEEDBACK todo: switch a display's input from a CDE chord (Win11 laptop on the monitor's HDMI-1). Indicative, one host, one monitor model.

## Setup

- Monitors: 2× LG UltraFine 27US550 (capabilities `US550`, MCCS 2.1). Left on iGPU DP-5 (DDC bus `/dev/i2c-16`), right on HDMI-A-2 (`/dev/i2c-11`). Laptop on the left monitor's HDMI-1.
- `ddcutil` 2.2.0 (Debian package). The i2c nodes get a uaccess ACL (`crw-rw----+ root i2c`), so no group membership or root is needed at the seat.

## Results

1. **Standard VCP 0x60 is write-only.** The capabilities string lists `60(11 12 0F)` (HDMI-1, HDMI-2, DP), but a read always returns 0 (`Invalid value (sl=0x00)`), and LG's 0xF4 reads `0x07` on both monitors whatever the input. CDE cannot read which input a monitor shows; a toggle has to track it itself.
2. **0x60 away from DP does not stick.** `setvcp 60 0x11` blanks the panel, then the monitor returns to DP at once, with the laptop's signal present (and also on an empty port). A manual OSD switch to HDMI-1 sticks.
3. **LG vendor switch sticks.** `ddcutil --bus 16 --i2c-source-addr=0x50 --noverify setvcp 0xf4 0x90` (HDMI-1) held Windows on the panel. Back to CDE: `setvcp 60 0x0f`, or `0xf4 0xd0` with the same source address. Each write took 0.13–0.26 s, and DDC on the DP channel kept answering while the panel showed HDMI.
4. **The monitor drops DP hotplug after about 20 s on the other input.** 20.5 s after the 0xF4 switch, the kernel sent two drm `change` uevents 0.9 s apart (DP-5 disconnected, then reconnected). Short switches (≤ 16 s, test 2) caused no uevent and no CDE output event.
5. **CDE does not return workspaces after a live replug.** On the disconnect CDE migrated DP-5's workspaces to HDMI-A-2. On the reconnect it adopted DP-5 as a fresh output with an empty new workspace and left the migrated ones on the right. `last_output` is recorded (`persist/workspace`), but `restore_target` is consulted only at startup restore and saved-open, never on a live reconnect. This also affects any monitor power-cycle, not only the KVM switch.

## Consequences for a design

- The switch itself is a small spawn (`ddcutil` or a ~100-line in-process DDC write); the per-model input codes (0x60 vs LG 0xF4 at source 0x50) belong in config per output.
- The hard part is item 5 (plus item 4 making it routine): CDE must either keep a disconnected output's workspaces parked for that connector and give them back on reconnect, or treat a "switched-away" output as held (no migration) for the duration of the switch. The first also fixes ordinary monitor power-cycles.

## Follow-up measurements (2026-12-15, for plan 57)

6. **A raw in-process write works without ddcutil.** `ioctl(I2C_SLAVE=0x0703, 0x37)` on `/dev/i2c-16`, then one 7-byte write `[src, 0x84, 0x03, vcp, hi, lo, chk]` with `chk = 0x6E ^ src ^ 0x84 ^ 0x03 ^ vcp ^ hi ^ lo`. Brightness 100→90→100 read back each time: `51 84 03 10 00 5a f2`, `51 84 03 10 00 64 cc`.
7. **The LG vendor code works in both directions.** Raw `50 84 03 f4 00 90 dd` (HDMI-1) held Windows for 6 s, and `50 84 03 f4 00 d0 9d` (DP) returned to CDE (the user watched it). No hotplug in a 6 s hold.
8. **Access comes from ddcutil's udev rule.** `/usr/lib/udev/rules.d/60-ddcutil-i2c.rules` tags `i2c-dev` nodes of display adapters (`ATTRS{class}=="0x030000"`) `uaccess`. Without ddcutil installed (or an equivalent rule) the nodes are root-only.
9. **Bus per connector:** ddcutil chose the DP AUX bus for DP-5 (`/sys/class/drm/card1-DP-5/i2c-16`, the connector directory's `i2c-*` child; the `ddc` link points at `i2c-13`) and the `ddc` link for HDMI-A-2 (`i2c-11`, no `i2c-*` child).
