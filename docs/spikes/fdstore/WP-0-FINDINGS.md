# Spike: systemd fd store across a SIGKILLed service (L1 adoption premise)

Date: 2026-11-30 · host: host-a · systemd 257 (257.13-1~deb13u1) · result: **indicative** (a user-manager transient service; `cde-login` is a system service, same `service.c` fd-store code path).

Question: can a restarted `cde-login` get its previous run's session fds back from systemd, so adoption needs no reconstruction from logind and procfs?

Harness: `main.rs` (built from `Cargo.toml.txt`, libc only). On a fresh start it forks a peer that holds the other ends of a `socketpair` and a pipe, opens a pidfd on the peer, and sends each of the three fds to `$NOTIFY_SOCKET` with `FDSTORE=1` and its `FDNAME`. On a start with `LISTEN_FDS`, it checks each fd: `pidfd_send_signal(pidfd, 0)`, a `ping` echoed over the socket, one byte read from the pipe. Run as:

```sh
systemd-run --user --unit=fdspike-<n> -p FileDescriptorStoreMax=8 -p Restart=always -p RestartSec=1 \
  -p KillMode=process -p NotifyAccess=main --setenv=FDSPIKE_LOG=<log> <path>/fdspike
# then: kill -9 <MainPID>; kill -9 <MainPID>; systemctl --user restart fdspike-<n>
```

`KillMode=process` stands in for `cde-login`'s real layout, where the workers live in logind session scopes outside the service cgroup.

Result (`run.log`):
- Each of the three starts after the fresh one (SIGKILL, SIGKILL, then `systemctl restart`) got `LISTEN_FDS=3`. The pidfd still named the live peer (signal 0 returned 0), the socket echoed `ping`, and the pipe delivered its byte.
- `LISTEN_FDNAMES` came back as `pidfd:ready:sock`, not in store order, so fds must be looked up by name.
- The stored fds stay in the store after they are handed over (`NFileDescriptorStore=3` after the restarts), so a consumer removes them with `FDSTOREREMOVE=1` when the session they belong to ends.
- Not exercised (documented behaviour, `FileDescriptorStorePreserve=restart` default): the store is released when the unit is stopped or fails (including `start-limit-hit`).
