# Architecture

This document specifies how oxinit is built. It is written for the person
implementing it, not for someone evaluating it. Where a decision has a
non-obvious reason, the reason is stated.

See [ROADMAP.md](ROADMAP.md) for what is implemented.

## Process model

PID 1 does supervision and nothing else. It tracks unit state, forks and reaps
children, owns the cgroup hierarchy, holds socket-activation file descriptors,
and sequences shutdown.

Everything else is a separate process talking to PID 1 over a unix socket:

- `oxctl` — the CLI client.
- `oxlogd` — reads service output, writes it somewhere. See [Logs](#logs).
- Device management — uevent handling, if it ever exists.
- A user's services — run by that user's own manager, `oxinit --user`, which
  is the same supervisor as a separate process. See
  [User managers](#user-managers).

The reason is blast radius. A bug in a log shipper kills a log shipper. A bug in
PID 1 kills the machine. Code that does not need to run in PID 1 does not run in
PID 1.

## Failure policy

PID 1 cannot exit. If it does, the kernel panics. Everything below follows from
that.

**No panic.** Every crate that runs inside PID 1 denies the lints that produce
them — not just the binary, because a panic in the unit parser is a panic in
PID 1 exactly as much as one in the event loop:

```rust
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
```

`oxctl`, `oxlogd` and `xtask` do not carry it. They are separate processes, and
a panic in one kills that process and nothing else — which is the whole reason
they are separate.

Errors are values. Fallible operations return `Result`. Error types are defined
with `thiserror` per crate.

**Unwind, never abort.** The release profile sets `panic = "unwind"`. An abort
in PID 1 is a kernel panic — the process dies and the kernel has nothing to fall
back to. Unwinding gives one more chance to recover.

**Catch what escapes.** Each event-loop handler is wrapped in
`std::panic::catch_unwind`. A panic in one handler unwinds to the loop boundary,
gets logged, and the loop continues with the next event. A dispatch bug in
service start must not take down the reaper.

`catch_unwind` is a backstop, not a safety net, and it has one hole worth
knowing: a panic raised while another panic is already unwinding — that is, from
a `Drop` implementation — aborts the process, and no `catch_unwind` can
intercept it. In PID 1 that abort is a kernel panic. So `Drop` implementations
in the `oxinit` crate must not do anything fallible. Close descriptors, free
memory, and nothing else. The lint policy above is what keeps this true, since
the panicking constructs it denies are the ones that would otherwise appear in a
destructor.

**Last resort.** If the event loop itself cannot continue — the epoll fd is
gone, the signalfd is unreadable, the state machine is inconsistent — PID 1
spawns `/bin/sh` on `/dev/console` and keeps reaping. This leaves a machine that
an operator can log into and inspect. It never calls `exit()`.

**The one exception, and it is not an error path.** In a container, the end of
an ordered shutdown *is* exiting — see [Machine or container](#machine-or-container).
Nothing else in the process calls `exit()`, and no failure of any kind reaches
it: a container whose event loop has broken falls back to a shell like every
other machine, because a bug in the supervisor is not a reason to take the
container down.

**A user manager is not PID 1,** and the rules above are about PID 1. It holds
itself to the same lints and the same `catch_unwind` — it is the same code —
but where PID 1 must never exit, a user manager whose loop cannot go on exits
with a failure rather than spawning a shell on a console it does not own. That
is the second and last `exit()` in the crate, and it is reachable only with
`--user`. See [User managers](#user-managers).

## Unsafe policy

Syscalls go through [`rustix`](https://docs.rs/rustix), which wraps the raw
interface in safe Rust. Prefer it over `libc` everywhere.

Some things `rustix` does not cover — `fork` semantics between fork and exec,
`signalfd_siginfo` decoding, `clone` flags, the typed argument of a watchdog
`ioctl`. That code lives in one module, `oxinit::sys::raw`, and nowhere else. Every `unsafe` block in it carries a
`// SAFETY:` comment stating the invariant that makes it sound and why the
invariant holds at that call site.

A reviewer should be able to audit all unsafe in the project by reading one
file — and that is enforced rather than asked for. The `oxinit` crate carries
`#![deny(unsafe_code)]`, and `sys::raw` is the single module that relaxes it
with an `#[allow]`; a second `unsafe` block anywhere else in the crate stops
compiling. Every crate that should contain none at all carries
`#![forbid(unsafe_code)]`, which cannot be relaxed by anything downstream of
it.

The two test fixtures, `notify-probe` and `listen-probe`, are the exception:
they reconstruct inherited descriptors, which is `from_raw_fd` and therefore
`unsafe`. They are not part of the running system and are installed only in a
test image.

## Concurrency

Synchronous. One thread. One `epoll` loop. No async runtime in PID 1.

An async runtime is a work-stealing scheduler, a reactor, and a timer wheel
running underneath the process that must never fail. It is a large dependency
surface, it complicates `fork` (the child inherits a runtime it must not use),
and it buys nothing: PID 1 is not throughput-bound. It waits on a handful of
file descriptors and reacts.

`oxctl` and other out-of-process components may use whatever they like.

## Boot sequence

This is the milestone 0 path, in order.

1. **Verify `getpid() == 1`.** If not, print an error and exit. Running the
   supervisor as a normal process is a mistake worth catching immediately.
2. **Mount the pseudo-filesystems.** Nothing else works before this:

   | Mount point      | Type       |
   |------------------|------------|
   | `/proc`          | `proc`     |
   | `/sys`           | `sysfs`    |
   | `/dev`           | `devtmpfs` |
   | `/dev/pts`       | `devpts`   |
   | `/dev/shm`       | `tmpfs`    |
   | `/run`           | `tmpfs`    |
   | `/sys/fs/cgroup` | `cgroup2`  |

   A mount point that is already mounted is skipped, and that is asked before
   mounting rather than inferred from the error: mounting over an existing
   mount is `EBUSY` where oxinit has the privilege and `EPERM` where it does
   not, and `EPERM` is also what a genuinely missing filesystem returns. The
   test is two `stat` calls — a directory and its parent share a device unless
   something is mounted between them — which needs no `/proc`, and `/proc` is
   the first entry in the table.

   `EPERM` on the rest is collapsed into a single line. Under a container
   runtime every entry is either already mounted or forbidden, and seven copies
   of "not permitted" describe work that is already done and offer nothing to
   do about it.
3. **Wire the console.** Fill in whichever of fds 0, 1 and 2 is not already
   open, from `/dev/console`. Before this, output goes nowhere and debugging
   early boot is guesswork.

   **What was inherited comes first.** A container runtime execs PID 1 with
   stdio already connected to the pipes it collects logs from, and those images
   have a `/dev/console` too, so redirecting onto it unconditionally sent every
   line oxinit wrote to a device nobody was reading. The test is not "am I in a
   container" but whether the descriptor is open, which is the exact question
   and gives the same answer on a machine: the kernel hands init `/dev/console`
   when the image has one, and this keeps it. It opens the console itself in
   the case the code was written for — an image where the kernel found no
   console, and left the descriptors closed.

   Whatever stdio is, it may stop working. A virtual terminal is hung up when
   the session on it ends, and every write after that fails; `println!` panics
   on a failed write, and a panic in PID 1 is the kernel's. So oxinit prints
   with `say!` and `report!`, which drop the line, and the lints refuse the
   standard library's macros.
4. **Detect the environment.** Machine or container, said once. See below.
5. **Raise how many files a process may ask to have open** from the kernel's
   4096 to 524288, which is what systemd gives. Everything on the machine
   inherits it from PID 1, sessions included, and at 4096 a container engine's
   port proxy ended at about 700 connections. The limit a process starts with
   stays at 1024, for programs that use `select(2)`. A number other than the
   kernel's was chosen by someone, as a container's runtime does, and stays.
6. **Block all signals** with `sigprocmask(SIG_SETMASK, <full set>)`.
7. **Create the signalfd** for the full set.
8. **Set the hostname** from `/etc/hostname`, defaulting to `localhost`.
9. **Build the event loop** — create the epoll fd, register the signalfd,
   create the control socket, notify socket, and timerfd.
10. **Load units** from the unit directories, build the graph, reject cycles.
11. **Start the default target.**
12. **Open the hardware watchdog,** if one is configured — last, so that the
    first write to it is the loop's own first turn. See
    [Hardware watchdog](#hardware-watchdog).

Steps 1–3 are the whole of milestone 0 alongside a reap loop and a shell.

## Machine or container

oxinit is a plausible PID 1 for a container: the job there is reaping orphans,
forwarding signals, and supervising more than one process, which is most of
what it already does. What it needs is to stop assuming it booted a machine.

**Exactly one thing keys off the answer.** On a machine, a shutdown ends in
`reboot(2)`. In a container it ends by exiting, because the machine is not
oxinit's to reboot and the container lives exactly as long as its PID 1 does.
(The hardware watchdog follows from the same answer: a container leaves the
host's alone. A third environment, the user manager, is not detected but asked
for with `--user`, and also ends by exiting.)
A supervisor that stopped every unit and then stayed running is a container
that will not stop, and `docker stop` ends that with `SIGKILL` and exit 137
ten seconds later.

Everything else decides on its own local evidence. Whether to open
`/dev/console` is answered by whether stdio is already open; whether to mount
`/proc` is answered by whether something is mounted there. Those questions have
exact answers, and "am I in a container" does not: a privileged container has a
console and can mount, and an initramfs may arrive with filesystems already
mounted. Deriving the specific from the general would be wrong in both
directions.

Detection is four checks, first match wins, ordered by how much each proves:

| Evidence                | Says                                            |
|-------------------------|-------------------------------------------------|
| `$container`            | The runtime's own name for itself. systemd's convention, followed by podman, LXC and nspawn. |
| `/run/.containerenv`    | podman.                                          |
| `/.dockerenv`           | Docker.                                          |
| No `CAP_SYS_ADMIN`      | Some runtime, unidentified.                      |

The last is the backstop for a runtime that leaves no marker. PID 1 of a
machine has every capability — the kernel starts it with a full set and nothing
has run yet to take any away — so one missing `CAP_SYS_ADMIN` was started by
something that dropped it. It proves there is a runtime and cannot say which,
which is why it is last, and it is incomplete in the other direction:
`--privileged` keeps the full set, and such a container is indistinguishable
from a machine here. That is what the three checks above it are for.

The exit status is the reply to the runtime: `0` for power off and halt, and
`133` — systemd's convention, honoured by podman — for a reboot oxinit cannot
perform itself. There is no `sync` and no read-only remount on the way out. The
filesystems are the runtime's, oxinit is not permitted to seal them, and
flushing the host's disks from inside a container is not its call.

## Signals

All signals are blocked with `sigprocmask` at startup and read through a
`signalfd` registered in epoll.

This is not a style preference. A signal handler runs at an arbitrary point in
the program and may only call async-signal-safe functions — no allocation, no
locks, no logging, no arbitrary Rust. The usual workaround is a
self-pipe plus a flag, which is a worse `signalfd`. Blocking everything and
reading signals as event-loop input deletes the entire async-signal-safety
problem class. There are no signal handlers in oxinit.

**PID 1 has no default signal dispositions.** The kernel does not apply default
actions to signals sent to PID 1. `SIGTERM` and `SIGINT` do not terminate it;
they do nothing at all unless the process explicitly handles them. This is a
kernel property, not something oxinit implements. It also means a signal oxinit
forgets to handle is silently ignored — the failure mode is an unresponsive
init, not a dead one.

That is why the table is written down rather than left implicit:

| Signal    | Action                                                          |
|-----------|-----------------------------------------------------------------|
| `SIGCHLD` | Reap, and apply each unit's restart policy.                      |
| `SIGTERM` | Ordered shutdown, then power off.                                |
| `SIGINT`  | Ordered shutdown, then reboot.                                   |
| `SIGPWR`  | Ordered shutdown, then power off.                                |
| `SIGUSR1` | Ordered shutdown, then halt without cutting power.               |
| `SIGUSR2` | Report every unit's state. Changes nothing.                      |

`SIGTERM` means power off because that is what a container runtime means by
it, and it is the whole of the contract `docker stop` and a Kubernetes pod
deletion rely on. On a machine it is not a signal anyone sends to PID 1 by
accident. `SIGINT` is what the kernel delivers for Ctrl-Alt-Del.

A user manager has nothing to power off, reboot or halt. `SIGTERM`, `SIGINT`,
`SIGPWR`, `SIGUSR1` and `SIGHUP` all mean the same to it — stop every unit,
then exit — and `SIGHUP` is in that list because it is what a session that
ended sends.

## Shutdown

Shutdown is a **state the supervisor is in**, not a function that runs to
completion.

Stopping a unit means signalling it and waiting — for its cgroup to empty, or
for its stop timeout — and both of those arrive as events on the same epoll
loop as everything else. A blocking shutdown routine would have to
re-implement the reaper, the timers, and the cgroup notifications it is
waiting on, during the one part of the boot where getting it wrong strands the
machine. So instead every unit is asked to stop, the ordinary loop keeps
running, and each event is also a chance to notice that the last unit has
gone.

Units are stopped in the reverse of the order they started, so a service goes
down before whatever it was ordered after.

A target or a socket unit runs no process, so there is nothing to signal and
nothing to wait for: it stops the moment it is asked to. Sending it through
the ordinary path would leave it `Deactivating` forever, waiting on an event
only a process can produce — and a shutdown waiting on that never finishes.

A unit waiting out a restart backoff is likewise not running and not coming
back, so its pending restart is abandoned rather than waited on.

A daemon can move itself out of the cgroup it was started in — elogind does,
into the hierarchy it manages as a cgroup controller. Its cgroup is then empty
and signalling the cgroup reaches nothing, so the stop also signals the
process oxinit forked whenever `/proc` puts it outside the unit's cgroup, and
the escalation at `stop-sec` sends that process `SIGKILL` when `cgroup.kill`
cannot have reached it. Its exit then ends the stop: the `populated` event it
took with it is not coming.

There is a whole-shutdown deadline on top of each unit's `stop-sec`. It is not
the normal mechanism — it is the backstop for a unit whose stop path is itself
broken. A machine that will not power off is worse than one that loses a
service's last write. The loop wakes for it like it does for the watchdog: a
unit that never stops sends no event, and a deadline only checked on events
was a machine that waited for ever.

Then `sync`, remount `/` read-only, and `reboot(2)` with the matching command.
The order is the whole of it: an unflushed filesystem is what makes a reboot
lose data, and remounting read-only afterwards stops anything still holding a
write from making more. The remount is best-effort — an initramfs root cannot
be remounted read-only, and failing there would strand a machine that was
about to go down cleanly.

In a container none of that last paragraph happens: the shutdown ends by
exiting, with a status that tells the runtime which way. See
[Machine or container](#machine-or-container).

If the kernel refuses to reboot a machine, oxinit stays up with everything
stopped and says so. It does not exit: PID 1 exiting is a kernel panic.

A hardware watchdog is let go of last, immediately before `reboot(2)` —
disarmed for a power off or a halt, left running into a reboot. See
[Hardware watchdog](#hardware-watchdog).

Children get the mask reset between `fork` and `exec`. An inherited full block
mask breaks nearly every daemon, and it breaks the service manager too: a
service that starts with `SIGTERM` blocked cannot be stopped, only killed.

oxinit does this reset itself, in its own `pre_exec` hook, rather than leaving
it to the standard library. `Command` makes no documented promise about the
child's signal mask; the implementation that happens to clear it does so
before `pre_exec` runs, where nothing oxinit writes can observe whether it
happened. A requirement this load-bearing does not rest on an implementation
detail.

## Hardware watchdog

A hung PID 1 is the one failure nothing on the machine can recover from. A
crashed service has PID 1 to restart it; PID 1 has nothing above it, and a
PID 1 stuck in a handler that never returns does not crash — it just stops
reaping, restarting and answering. A hardware watchdog is outside it: a timer
in the chipset that resets the machine unless it is written to within its
timeout. oxinit is what writes to it.

**Configuration.** Off unless configured. `/usr/lib/oxinit/watchdog.toml`,
replaced wholly by `/etc/oxinit/watchdog.toml` exactly as a unit file in
`/etc` replaces the packaged one, then the kernel command line, key by key:

```toml
device      = "/dev/watchdog0"  # the default
timeout-sec = "30s"             # required; "0s" is no watchdog
boot-unit   = "boot-ok"         # optional, with boot-sec
boot-sec    = "3min"
```

| Key           | Command line                     | Meaning                                          |
|---------------|----------------------------------|--------------------------------------------------|
| `device`      | `oxinit.watchdog.device=`        | The device. Default `/dev/watchdog0`.            |
| `timeout-sec` | `oxinit.watchdog.timeout-sec=`   | Asked of the driver. Whole seconds; `0s` is off. |
| `boot-unit`   | `oxinit.watchdog.boot-unit=`     | The unit whose coming up confirms a boot.        |
| `boot-sec`    | `oxinit.watchdog.boot-sec=`      | How long it has, from oxinit's start. `0s` is no deadline. |

The command line is per key where the files are whole, because they answer
different questions: a file is an installation's configuration, and a command
line entry is one boot's exception to it — a boot manager entry, or a test
image that wants the deadline short. Values are durations as in units, an
unknown key under the prefix is an error, and an error in any of it is said
on the console and leaves the watchdog unopened.

**Fed from the loop, not from a handler.** The write happens in the loop body,
once per wake-up, after every handler has run — not as an alarm on the
deadline heap and not inside any handler. What keeps the machine alive is
therefore exactly the loop coming round: a handler that never returns, a heap
that stops firing, a loop that has given up and fallen back to the console
shell all stop the writes. `epoll_wait` is given a timeout for this and only
this; nothing else in oxinit wakes without a descriptor.

The interval is half the timeout the driver settled on. `WDIOC_SETTIMEOUT`
returns what the hardware can actually count, which need not be what was
asked, and the interval follows the answer. A driver that will neither take a
timeout nor report its own is written to every second. The write is one byte
that is not `V`, the keepalive every driver has understood since before the
ioctl existed.

**Opened last, and looked for again.** The device is opened after the
default target has been started, so the first write is the loop's first turn.
A device that is not there — a driver built as a module that nothing has
loaded yet — is not an error: it is tried again every interval until it
appears, and said once. The descriptor is `CLOEXEC`, because a service that
inherited it could keep a hung machine alive, or reset a working one by
closing it.

A watchdog an initramfs started before oxinit keeps counting until then, and
opening it takes it over. A watchdog device is single-open, so while oxinit
holds it nothing else can stop or feed it.

**The boot deadline.** With `boot-unit` and `boot-sec`, a boot has to confirm
itself: the named unit has to *come up* — reach `Active`, or, for a
`oneshot`, which never does, run to a clean exit — within `boot-sec` of
oxinit starting. Until it has, the watchdog is fed only up to the deadline.
Past it, oxinit stops writing for good and the hardware resets the machine
one timeout later. That is what lets a boot manager that counts attempts see
a boot that hung — in a unit, in the graph, anywhere short of the unit that
says "this boot worked" — as a failed attempt, the same as a kernel panic.

- *Final.* A unit that comes up after the deadline does not rescue it: the
  decision was made, the timer is running, and feeding it again would make
  the outcome depend on how long the reset happened to take.
- *Stopping and reset are different answers.* Overdue, oxinit stops feeding
  rather than rebooting cleanly. The deadline exists for a boot that went
  wrong, and the reset is the one path that does not depend on whatever went
  wrong.
- *A shutdown suspends it.* A boot interrupted by an operator is not a boot
  that hung, and the shutdown has its own deadline. The writes continue.
- *A boot unit that does not exist* is said at boot, and the deadline still
  applies: the configuration asked for a confirmed boot, and nothing can
  confirm this one. Running without the deadline would be a different
  configuration, not a smaller version of it.
- *Measured from oxinit's start.* Firmware, kernel and initramfs come before
  it, and bounding those is the job of whatever armed the watchdog first.

**Shutdown.** The writes continue through the ordered stop — a shutdown that
hangs is a hung PID 1. At the end, after `sync` and the read-only remount and
immediately before `reboot(2)`:

| Ends in             | The watchdog                                                       |
|---------------------|--------------------------------------------------------------------|
| power off, halt     | Disarmed: `V`, then close — the magic close. A halted machine must stay halted. |
| reboot              | Written once more and left running. A kernel that hangs on the way down is reset into the reboot it was asked for. |

A kernel built with `CONFIG_WATCHDOG_NOWAYOUT` refuses the magic close; such a
machine halts and is reset one timeout later, and the kernel log says why.
Many drivers stop themselves at the kernel's reboot notifier, which runs
after the point where the hang above could happen.

**Never in a container, never in a user manager.** A privileged container can
open the host's `/dev/watchdog`, and whether the host resets is not a
container's call. A user manager has no business with hardware at all.

`oxinit-watchdog` holds the configuration and every timing decision — when to
open, when to write, when the deadline has passed, what to do at the end — as
a state machine that takes the time since oxinit started as an argument and
makes no syscall. The device, the two ioctls (in `sys::raw`) and the writes
are in the `oxinit` crate.

## Reaping

PID 1 inherits every orphaned process on the machine and must reap them, or the
process table fills with zombies.

`SIGCHLD` does not queue. If four children exit while the signal is blocked, the
signalfd reports **one** `SIGCHLD`. Reaping one child per signal leaks the rest.

On each `SIGCHLD`:

```
loop waitpid(-1, WNOHANG)
    > 0     -> a child exited; dispatch to its unit, continue
    == 0    -> children remain but none have exited; stop
    ECHILD  -> no children at all; stop
```

The pid may belong to no unit — an orphan that was reparented here. That is
normal. Reap it and move on.

## Event loop

One epoll fd. The registered descriptors:

**signalfd** — all signals. Readable means one or more signals are pending.

**Control socket** — `SOCK_SEQPACKET` unix socket at
`/run/oxinit/control.sock`, mode `0600`. `SOCK_SEQPACKET` preserves message
boundaries and is connection-oriented, so a request is exactly one `recv` and
there is no framing layer, no length prefix, and no partial-message state to get
wrong. `SOCK_STREAM` would require all three; `SOCK_DGRAM` would drop the
connection semantics needed to reply.

**Timerfd** — one per clock, each paired with a `BinaryHeap<Deadline>`. The
monotonic one carries every relative deadline; the realtime one carries
absolute calendar moments. See [Timers](#timers). Restart
backoff, start timeouts, and watchdog intervals all become entries in the heap.
The timerfd is armed for the earliest deadline. When it fires, every expired
entry is popped and dispatched, then it is rearmed. One fd per timer would mean
hundreds of descriptors and an epoll registration on every restart.

**Notify socket** — `SOCK_DGRAM` unix socket at `/run/oxinit/notify`. Services
with `type = "notify"` send readiness and status here. See below.

**cgroup.events** — one per running service cgroup, registered with `EPOLLPRI`.
Kernel notification that the `populated` key changed. See cgroup v2 below.

**Listening sockets** — one per address a socket unit binds, registered with
`EPOLLIN` while its service is down. Readable means a connection is waiting.
oxinit does not accept it; it starts the service, which does. See socket
activation above.

`epoll_wait` blocks with no timeout, with one exception: with a hardware
watchdog configured, it is bounded by when the watchdog is next due. That is
the only thing in oxinit that wakes the loop without a descriptor becoming
ready, and the reason is in [Hardware watchdog](#hardware-watchdog).

epoll hands back one `u64` per registration and nothing else, so the token has
to carry both what kind of descriptor woke the loop and which one: the high
half is the kind, the low half is the id. A flat numbering with reserved ranges
would work too, right up until one range outgrew its reservation and silently
aliased another.

## sd_notify and socket activation

oxinit implements two protocols that originated in systemd:

**`sd_notify`** — the service inherits `NOTIFY_SOCKET` in its environment,
pointing at `/run/oxinit/notify`, and sends newline-separated `KEY=value`
datagrams. Supported keys:

| Key          | Meaning                                                   |
|--------------|-----------------------------------------------------------|
| `READY=1`    | Startup complete. Transitions `Activating` → `Active`.    |
| `STATUS=`    | Free-text status string, shown by `oxctl status`.         |
| `WATCHDOG=1` | Keepalive ping. Resets the watchdog deadline.             |

Unknown keys are ignored.

The sender is validated with `SCM_CREDENTIALS`. The notify socket has
`SO_PASSCRED` set, and datagrams are read with `recvmsg`; the kernel attaches an
ancillary `SCM_CREDENTIALS` message containing the sender's pid, uid, and gid,
which the sender cannot forge. A datagram with no credentials attached, or whose
pid is not in a known service cgroup, is dropped.

`SO_PEERCRED` does **not** work here. It reports the credentials of the peer
that called `connect()` or `socketpair()`, and services send with `sendto()` on
an unconnected `SOCK_DGRAM` socket, so there is no peer to report. Reading
`SO_PEERCRED` on the notify socket returns the credentials of oxinit itself.

**Socket activation** — oxinit creates and binds the listening sockets, then
passes them to the service as inherited descriptors starting at fd 3, with
`LISTEN_FDS` set to the count, `LISTEN_PID` set to the service's pid, and
`LISTEN_FDNAMES` set to a colon-separated list of names. A service must check
that `LISTEN_PID` matches its own pid before trusting `LISTEN_FDS`.

The descriptors belong to oxinit and are never closed. That is what the
feature buys:

- A unit ordered after a socket can rely on the address being **bound**, which
  is a fact. "The service started" is a guess.
- A restart does not refuse connections. The listening socket outlives the
  process that was serving them, so they queue in the kernel.
- The service need not run until something wants it.

**`LISTEN_PID` is why oxinit builds the child's exec image itself.** Its value
is the pid of the process the descriptors were passed to, and that pid does not
exist until after the `fork` — at which point nothing may allocate. So the
argv and environment are laid out in the parent with a fixed-width gap where
the digits go, the child writes them in, and the child execs that image
directly from the `pre_exec` hook. `Command`'s own environment is not used at
all; oxinit decides exactly what a service sees. See `sys::raw::Image`.

`LISTEN_FDS`, `LISTEN_PID`, `LISTEN_FDNAMES`, `NOTIFY_SOCKET` and
`WATCHDOG_USEC` are never inherited from oxinit's own environment. A service
sees the values oxinit set for it, or nothing — a stale `LISTEN_FDS` would
point it at a descriptor table it does not own.

**Watching a socket is conditional.** A registered listening descriptor stays
readable until someone accepts the connection, and oxinit never accepts
anything, so a descriptor left registered after the service starts would spin
the loop at full speed. It is therefore registered exactly while its service is
`Inactive` or `Failed`, and deregistered — not closed — otherwise.

That is done as one reconciliation pass at the end of every loop iteration
rather than as an arm/disarm call in each of the dozen places a service can
change state. It is idempotent, it cannot be forgotten by a path added later,
and the cost of getting it wrong is either a service that can never be
activated again or an event loop at 100%.

**Each `listen` entry means the address it names.** IPv6 sockets get
`IPV6_V6ONLY`, so `[::]` does not also claim every IPv4 address — without it a
unit listing both `0.0.0.0:22` and `[::]:22` fails its second bind with
`EADDRINUSE` for reasons nothing in the configuration explains. TCP sockets get
`SO_REUSEADDR`, or a restart is refused for as long as the kernel holds the old
socket in `TIME_WAIT`, which is exactly the window a service manager restarts
things in.

**A socket unit cannot share a name with its service.** Unit names are unique
across kinds, which is what lets `requires`, `after`, and `oxctl` take a bare
name; so the socket names its service with a required `service` key rather than
by convention. A socket does not pull its service in, either — a service
reachable from `default` starts at boot whether anything connects or not, which
is the opposite of what activation is for.

These are implemented deliberately, and the distinction from unit-file
compatibility matters:

- `sd_notify` and `LISTEN_FDS` are **runtime protocols**. They are a stable,
  small, documented wire contract that thousands of daemons already speak.
  Implementing them costs a few hundred lines and makes existing software work
  unmodified.
- systemd `.service` files are a **configuration format** defined by an
  implementation, not a specification. Supporting a subset means inheriting
  semantics that are only pinned down by systemd's source, and the subset is
  never the one a given distribution actually uses. oxinit does not do this.
  See the non-goals in [README.md](README.md).

## Units and dependencies

Units are TOML files. The full key specification is in
[docs/UNIT_FORMAT.md](docs/UNIT_FORMAT.md).

A unit is a service, a target, a socket, or a timer, determined by which
section it carries. Targets run no process; they exist to be depended on, so that a
dependency on one pulls in a set of units. Socket units run no process either;
they own listening descriptors and name the service those belong to. The unit
named `default` is what boot starts.

**Requirement and ordering are orthogonal.** This is the one design idea worth
taking from systemd unchanged. "A needs B to be running" and "A must start after
B" are different statements, and conflating them makes both impossible to
express precisely.

| Key         | Meaning                                                                  |
|-------------|--------------------------------------------------------------------------|
| `requires`  | Hard dependency. If the dep fails to start, this unit does not start. Implies **no** ordering. |
| `wants`     | Weak dependency. The dep is started; this unit proceeds regardless of the result. |
| `after`     | Ordering only. Start after the named unit has finished activating. Creates no dependency. |
| `before`    | Ordering only. The inverse of `after`.                                   |
| `conflicts` | Mutual exclusion. Starting this unit stops the named unit, and vice versa. |

A unit that needs both — the common case — declares both:

```toml
requires = ["network-online"]
after    = ["network-online"]
```

`requires` without `after` starts both units with no ordering guarantee. That
is a legitimate configuration, and it is what you get if you only write
`requires`. The parser does not add ordering implicitly.

### From an order to a queue

Kahn's algorithm produces a topological order. What consumes it is not a loop.

`start` returns as soon as the child is forked, and a `notify` service is
`Activating` until `READY=1` arrives — which is an event. A loop calling
`start` down the resolved order would therefore have issued every start before
the first one finished activating, and `after` would mean "issued in this
order" rather than "not started until every named unit has finished
activating", which is what the unit format says.

So the resolved order is a **queue**. Every unit is enqueued, and a
reconciliation pass runs after every event: it starts each queued unit whose
`after` dependencies have all left `Activating`, and stops when none is
eligible. That is the shape shutdown already has, for the same reason — what
it is waiting for arrives as events, and re-implementing the reaper and the
timers to wait on them synchronously is how a machine gets stranded.

Three consequences worth stating:

- **`requires` is evaluated when the unit starts, not at load.** `requires`
  implies no ordering, so at that moment the requirement may not have run yet.
  Whether it has *already failed* is the only thing that can be known, and it
  is the thing the format promises to act on.
- **`conflicts` is enforced on start, and is symmetric.** Starting a unit stops
  what it excludes before it comes up, whichever side declared the exclusion —
  a unit should not have to be edited to be excluded by something it has never
  heard of. The graph separately refuses a unit set in which two conflicting
  units are both reachable, which is a load-time question and a different one.
- **Activation has to be bounded, or the queue deadlocks.** `start-sec` is in
  the same milestone as the gating for that reason: gating on a state with no
  exit is a boot that never finishes.

### Graph

Ordering edges form a DAG. Resolution is Kahn's algorithm:

1. Compute in-degree for every node from the `after`/`before` edges.
2. Push all zero-in-degree nodes into the ready set.
3. Pop, emit, decrement the in-degree of each successor, push any that reach
   zero.
4. If the emitted count is less than the node count, a cycle exists.

A cycle is a **load-time refusal**. oxinit does not start with a broken graph
and does not silently break the cycle by dropping an edge. It reports the cycle
path — `a → b → c → a` — and refuses to load. Recovering the path means walking
the remaining non-zero-in-degree subgraph with a DFS after Kahn terminates.

`requires` and `conflicts` edges do not participate in the topological sort.
They are evaluated at start time against the state machine.

## Service state machine

```
  Inactive ──(1)──> Activating ──(2)──> Active ──(4)──> Deactivating ──(5)──> Inactive
                        │                  │                  │
                       (3)                (6)                (7)
                        v                  v                  v
                     Failed             Failed             Failed

  Activating ──(8)──> Inactive                    oneshot completed, status 0

  Failed ──(9)──> Restarting ──(10)──> Activating
  Inactive ──(9)──> Restarting
```

Every edge:

| #    | From         | To           | Trigger                                                        |
|------|--------------|--------------|----------------------------------------------------------------|
| (1)  | Inactive     | Activating   | Start requested, and all `requires` and `after` are satisfied.  |
| (2)  | Activating   | Active       | The readiness condition for `type` is met.                      |
| (3)  | Activating   | Failed       | `fork`/`exec` failed, a `requires` dep failed, the process exited before readiness, or the start timeout expired. |
| (4)  | Active       | Deactivating | Stop requested, by `oxctl`, by a `conflicts`, or by shutdown.    |
| (5)  | Deactivating | Inactive     | The cgroup emptied within the stop timeout.                     |
| (6)  | Active       | Failed       | The main process exited nonzero or on a signal, or the watchdog deadline was missed. |
| (7)  | Deactivating | Failed       | The stop timeout expired and `cgroup.kill` was used.            |
| (8)  | Activating   | Inactive     | A `oneshot` unit's process exited with status 0. It does **not** become `Active`. |
| (9)  | Failed, Inactive | Restarting | The `restart` policy applies to how the unit stopped.         |
| (10) | Restarting   | Activating   | The backoff delay elapsed.                                      |

The states:

- **Inactive** — not running. The initial state.
- **Activating** — forked; waiting for the readiness condition determined by
  `type`. `simple` is ready immediately after a successful `exec`; `forking`
  when the parent exits and the cgroup is still populated; `oneshot` when the
  process exits successfully; `notify` when `READY=1` arrives.
- **Active** — running and ready.
- **Deactivating** — stop requested; `SIGTERM` sent, waiting for exit or for
  the stop timeout to expire, after which `cgroup.kill` is used.
- **Inactive** (again) — clean stop.
- **Failed** — start failed, the main process exited nonzero, the start timeout
  expired, or the watchdog was missed.
- **Restarting** — a transient state entered from `Failed` or `Inactive` when
  the `restart` policy applies. The unit sits here for `restart-sec`, scaled by
  exponential backoff, then transitions to `Activating`.

Backoff is per-unit and resets after the unit has been `Active` for longer than
the current backoff interval. Without the reset, a service that crashes once a
day eventually takes hours to come back.

**Why a unit is stopping is part of its state.** Transition (5) and transition
(9) are both reached by the cgroup emptying, and which one applies depends on
what asked for the stop:

| Cause     | On the cgroup emptying                                        |
|-----------|---------------------------------------------------------------|
| Requested | `Inactive`. An explicit stop overrides the `restart` policy.   |
| Watchdog  | The `restart` policy applies, exactly as it would to a crash.  |

That asymmetry is the point of a watchdog. It exists to turn a hang — which
nothing else detects — into a failure the restart policy can act on, so it
must not take the same path as `oxctl stop`.

Either way, a unit that had to be killed with `cgroup.kill` ends `Failed`
rather than `Inactive`, even when the stop was requested. It did not stop when
it was asked to, and that is worth reporting.

A `forking` service reaches `Active` with no process oxinit forked left to
watch, so from that point its cgroup is the only thing that knows whether it
is running. When that cgroup empties, the unit is gone — reported as an
abnormal end, because that is all that can honestly be said: the process that
exited was never a child of oxinit's, and there is no wait status anywhere to
read.

## cgroup v2

Every service gets a cgroup. This is how oxinit tracks processes, and it is
reliable in ways pid tracking is not: a double-forking daemon cannot escape it.

Hierarchy:

```
/sys/fs/cgroup/oxinit.slice/<name>.service/
```

**Delegation.** A controller is only usable in a cgroup if the parent enabled
it in `cgroup.subtree_control`, so `+memory +pids` is written twice on the way
down: once at the root, once on `oxinit.slice`. Only controllers the kernel
actually reports in `cgroup.controllers` are enabled — a kernel built without
the memory controller still boots, and the units that asked for `memory-max`
are the only thing that fails.

`cpu`, `cpuset` and `io` are handed down the same two steps, though no unit
key uses them. They are for what runs below a unit: a container engine that
has its unit's cgroup, or a user manager in a session, can only limit a
cgroup of its own with a controller every cgroup above it enabled, and those
above are oxinit's. Each is a write of its own, since the kernel takes all of
a write or none of it, and one it refuses is logged and left out.

Two things follow from `cpu`. CPU time under load is shared between cgroups
first — the services, then the processes in each — rather than between all
the processes of the machine alike. And a kernel with `RT_GROUP_SCHED` in
force lets no process outside the root cgroup have real-time priority once
the controller is on; that option is off by default, and off in Arch's kernel.

The root write is legal because the root cgroup is the one cgroup exempt from
the "no internal processes" rule, and PID 1 lives there. The slice write is
legal because the slice holds only child cgroups and never a process.

**Placement.** The pid is written to `cgroup.procs` between `fork` and `exec`,
by the child, before it becomes the service binary. Writing it after `exec`
races with the service forking its own children.

The value written is `0`, which the kernel reads as "the process doing the
writing". It is the only value that cannot already be stale by the time the
kernel parses it.

**What the child does between fork and exec.** Four things, in this order, and
the order is the design:

1. Reset the signal mask. Unconditional; see [Signals](#signals).
2. `setsid` and `TIOCSCTTY`, for a unit that declared `tty`.
3. Write `cgroup.procs`.
4. `setgroups`, `setgid`, `setuid`.

Step 3 has to come before step 4, because writing `cgroup.procs` needs exactly
the privilege step 4 drops. Within step 4, `setuid` last for the same reason —
reversing it drops the privilege the group calls need, and does so silently.

Step 2 is opt-in per unit and best-effort. A controlling terminal belongs to
one session, so inferring it from stdin happening to be a terminal would have
every service on a machine that boots to a console take it from the last one.
Its failure does not fail the unit: a shell without job control is a nuisance,
and a console that would not start is a machine with no way in. The fallback
console shell in `shell.rs` is not a unit and asks for it whenever stdin is a
terminal, because there is nothing else it could be competing with.

This is also why `Command::uid`/`Command::gid` are not used: they run before
`pre_exec`, which is the wrong side of step 2, and they pass only the primary
group to `setgroups`.

Everything the hook needs is resolved in the parent, before the fork. The
username is looked up against `/etc/passwd` and `/etc/group` there, and the
`cgroup.procs` descriptor is opened there, because the hook runs in a freshly
forked process where only async-signal-safe calls are legal — no allocation,
no opening files, no name lookup. That also means a unit naming a user who
does not exist fails with an error against that unit, rather than failing
somewhere unreportable after the fork.

The lookup parses `/etc/passwd` directly rather than calling `getpwnam`, which
resolves through NSS: `dlopen`, arbitrary third-party code, and a lookup that
can block on a network, none of which belongs in PID 1.

**Limits.** `[resources]` maps directly onto cgroup files:

| Unit key     | cgroup file  |
|--------------|--------------|
| `memory-max` | `memory.max` |
| `tasks-max`  | `pids.max`   |

An absent key is left alone rather than written as `max`, so a limit an
operator set out of band is not silently reset on every restart of a unit that
declares no limit of its own.

A declared limit that cannot be applied fails the unit. It is not a degraded
mode: the unit asked to be capped, and running it uncapped is not a smaller
version of that. This is the same stance the parser takes when it refuses a
typo in `[resources]` rather than reading it as "no limit".

**Accounting.** `memory.current` and `pids.current` are read on demand for
`oxctl status`. They are not polled.

**Emptiness.** `cgroup.events` contains a `populated` key that is `1` while any
process remains in the cgroup and `0` when the last one exits. The file
generates an `EPOLLPRI` event when the value changes, so oxinit registers it in
epoll and learns that a service is fully gone without polling.

`EPOLLPRI` and not `EPOLLIN`: the file is always readable, so `EPOLLIN` on it
would spin the loop at full speed. And the read that follows the notification
has to go through the *same descriptor* that was registered — kernfs clears
the condition per open file, so reading a freshly opened one would leave
`EPOLLPRI` asserted on the registered one forever. Every service cgroup is
therefore created before anything starts, and its `cgroup.events` descriptor
is opened once, registered once, and held for the life of the process. A
restart reuses it rather than churning the hierarchy and the registration.

This is what makes `type = "forking"` tractable. The daemon forks, the parent
exits, and the child is reparented to PID 1 with no relationship oxinit could
have tracked by pid. The cgroup still contains it, and `populated` still reads
`1`. When `populated` flips to `0`, the service is actually gone.

**Killing.** A stop is `SIGTERM` to every process in the cgroup, then
`cgroup.kill` once `stop-sec` elapses.

The polite half does read `cgroup.procs` and signal each pid, and that read is
racy — a process may fork between the read and the signal. That is tolerable
for `SIGTERM`, where the point is to ask. It is not tolerable for the kill,
which is exactly why the escalation is `cgroup.kill` (Linux 5.14+) rather than
more of the same: the kernel kills every process in the cgroup atomically,
with nothing to race.

A unit is `Deactivating` until its cgroup empties — not until its main process
exits, because a service that forked children is not stopped while they are
still running.

**Starting again.** A service may divide its cgroup: a container engine moves
itself into one below, makes others beside it, and hands controllers on to
them in `cgroup.subtree_control`. The kernel takes no process into a cgroup
that hands controllers on, and that is where the next start goes. A service
that ends in order can undo this; one that was killed cannot, and every
restart then failed with `EBUSY`.

So a start looks first. If the cgroup is divided, what is still alive in it is
killed with `cgroup.kill`, the cgroups below are removed from the deepest up,
and the controllers are taken back. Dying takes a moment, and PID 1 does not
wait for it: the start goes on when `populated` flips to `0`, and until then
the unit keeps the state it had. A stop in between cancels the start.

This ends what a killed engine left running, its containers included. A cgroup
that was not divided is left as it is, with any process an earlier run left in
it. A user manager can only remove a cgroup its user may: one made by another
user ID, as in a container with IDs of its own, is reported and stays.

Then the unit's cgroup goes on handing controllers to what stayed, and a start
in it fails. `subgroup` in `[service]` is for that: the process starts in a
cgroup below the unit's, which hands nothing on, and the service can remove
what is its own in its own way, as an engine does in its user namespace. It is
a key and not what every service gets, since a service that divides its cgroup
finds out where it is from `/proc/self/cgroup`, and has to know which of the
two that names. systemd has the same as `DelegateSubgroup=`. The other way,
asking PID 1 to remove them for the user's manager, would have PID 1 take
paths to delete from users.

The control socket's start of a service that is up is answered and starts
nothing. There is one process to watch per service, and a second would take
the place of the first.

## Logs

A service's output goes to a pipe, and the pipe goes to `oxlogd`, which writes
`/var/log/oxinit/<unit>.log`. `[service] output` picks between `console` — the
descriptors oxinit itself has, which is what happened before there was anything
else — `log`, and `null`.

**PID 1 reads no service output.** It creates the pipe, hands the write end to
the child, and passes the read end on. That is the whole reason there is a
second process, and it is the same argument that put `oxctl` out of process: a
service writing a megabyte a second must not be able to make PID 1 do work, and
a bug in a log writer must kill a log writer.

```
service ──write──> pipe ──read──> oxlogd ──> /var/log/oxinit/<unit>.log
                     ^
                     └── read end held, never read, by PID 1
```

**PID 1 keeps the read end rather than giving it away.** `oxlogd` is a
supervised service like any other and can restart. If PID 1 passed its only
copy, the last close would break every running service's stdout, and a service
killed by `SIGPIPE` because the log daemon bounced is worse than a service with
no logs. Keeping it means a reconnecting `oxlogd` is handed every descriptor
again, and a running service never notices there was a gap.

The cost: with nothing connected, output backs up in the pipe, and a service
that fills it blocks on write. oxinit raises the pipe to 1 MiB with
`F_SETPIPE_SZ` to widen that window, and `output` defaults to `console` so that
a machine with no `oxlogd` is never in this state by accident.

**PID 1 is the server.** `oxlogd` connects to `/run/oxinit/log.sock`,
`SOCK_SEQPACKET`, mode `0600`. PID 1 already owns a listening socket and an
event loop; the other direction would have PID 1 connecting to a service it
supervises, at every service start, and deciding what to do when that connect
fails. One shipper at a time: a second connection is refused rather than
racing the first for the same descriptors.

The message is the unit name, as bytes, with the read end attached as
`SCM_RIGHTS`. `SOCK_SEQPACKET` puts the name and the descriptor in the same
message with no framing, and the name is the only field there is — encoding one
string through a serializer would be ceremony around a `send`.

**One pipe per start, not per unit.** A restarted service gets a new pipe;
`oxlogd` sees EOF on the old descriptor, closes it, and is handed the new one.
The alternative — reusing a pipe across restarts — would mean the descriptor
outliving the process it was made for, and no EOF to say a service had gone.

**`stdout` and `stderr` share it.** The order in which a service wrote to its
two streams is information, and two pipes would destroy it: they would be read
independently and interleaved by whichever the reader reached first.

**Records are `<seconds>.<microseconds> <line>`.** No date formatting, so no
dependency for it, and the result sorts and greps as text. Rendering it as a
date is the reader's job. Lines are split by `oxlogd`, which buffers a partial
read until a newline arrives — bounded, because a service that writes a
megabyte without one must not grow `oxlogd`'s buffer to match.

**Rotation is by size.** At `max-size` the file is renamed `<unit>.log.1`, the
older generations shift down, and the oldest is dropped. Bounded disk per unit
is the property that matters; a time-based policy bounds nothing.

**`oxctl logs` reads the files.** It does not go through the control socket:
that is the one socket that has to stay responsive, and bulk data is exactly
what would stop it being. The path and the record format live in
`oxinit-log`, shared by all three programs, so there is one definition of
where a log is and what a line in it looks like.

**`oxlogd` uses `poll`, not `epoll`.** It watches a handful of descriptors and
the set changes on nearly every event — a service starts and one is added, a
service exits and one is dropped. That is the case `poll` is better at:
`epoll`'s advantage is a stable set of many descriptors amortising the
registration calls, and there is neither here. It is also not PID 1, so the
rules in [Concurrency](#concurrency) are guidance rather than law; it happens
to follow them because the same reasoning applies.

## Timers

A `[timer]` unit starts a service on a schedule. It runs no process and owns
no cgroup; being armed is the whole of what it does, which is why it costs an
entry in the deadline heap and nothing else.

**No new machinery.** M2 built one timerfd and a `BinaryHeap<Deadline>`
because restart backoff, start timeouts and watchdog intervals are all "wake
me in N". A schedule is the same statement, so a timer unit is one more
`Alarm` variant and not a second clock.

**Three keys, not systemd's five.** `on-boot` is the first firing, measured
from when the timer unit started; `interval` is every firing after it,
measured from the previous firing; `on-calendar` is wall-clock. Where more
than one applies, the soonest wins — the only reading of "and" that does not
silently ignore one of them.

Measuring `interval` from the previous *firing* rather than from the service's
last activation is the deliberate difference. It is what the key name says, it
does not depend on a transition the service may never make — a `oneshot`
service never reaches `Active` at all — and it is what anyone writing "every
hour" means.

**The calendar vocabulary is closed**: `hourly`, `daily`, `weekly`, and a
literal `HH:MM` or `HH:MM:SS`. Times are UTC; oxinit has no timezone database
and is not going to carry one. This is not a cron expression and will not grow
into one, for the reason the `%` specifier set is closed — it is not an escape
hatch for a language.

**A firing while the service is still running is skipped, not queued.** A job
that outlasts its own interval would otherwise accumulate copies of itself,
and the firing after it is one interval away either way. **A failed run does
not stop the schedule**: the timer is re-armed before the service is started,
because a timer says *when*, and what to do about a failure is the service's
`restart`.

**Two clocks.** A backoff, a stop timeout and a start timeout are all "this
long from now" and must not move when the clock is corrected: `CLOCK_MONOTONIC`,
relative. A calendar schedule is "at 03:30" and must stay at 03:30 however the
clock gets there: `CLOCK_REALTIME`, and **absolute**. Two timerfds, a heap
each, both in the same epoll loop.

Collapsing the second into the first — computing a delay once and arming a
monotonic timer with it — is what made an NTP correction move a nightly job.
The fix is to stop converting, not to recompute on a step: an absolute
deadline needs no recomputation, because the kernel compares it against the
same clock that changed. `TFD_TIMER_CANCEL_ON_SET` only makes the step
visible; it is not what makes the deadline right.

`Schedule` returns which clock it means — `Next::After(Duration)` or
`Next::At(Unix)` — rather than a delay that has already lost the distinction.

`oxinit-timer` holds the schedule types and the arithmetic, takes the current
time as an argument, and makes no syscall — so "what does this do at 23:59:59"
is a host test rather than something you find out in production.

## IPC

`oxctl` connects to `/run/oxinit/control.sock` and exchanges request/response
messages. Types live in the `oxinit-ipc` crate, shared by both sides.

Serialization is JSON initially. It is inspectable with `socat` during
development, which matters more than bytes on the wire for a socket that carries
a few messages per minute. `postcard` is the likely replacement once the message
set stops changing; the crate boundary is placed so this is a one-file change.

**`oxctl version` asks the process,** where `oxctl --version` names the file.
An update replaces files, and PID 1 or a user's manager goes on as what it was
until the next boot or login. A program that ships a unit with a new key needs
to know which of the two will read it, because an unknown key is a load error.
An oxinit from before this request answers it with an error, and is thereby
known to be older than 0.2.3.

Authorization is the socket's mode. `0600`, owned by root, in a root-owned
directory. There is no in-protocol authentication and no per-command
permissions. Access to the socket is full control of the machine.

**Nothing blocks.** A client connection is registered with epoll like every
other descriptor, so a client that connects and then says nothing costs a slot
and no time at all. One request per connection: the reply goes back and the
connection closes, which is why nothing has to remember anything between
messages.

There is a cap on concurrent clients. A client that never sends holds its slot
until it goes away, and that is bounded and only reachable by someone who can
already open this socket — which is to say someone who already has full
control. A timer to evict them would be machinery guarding nothing.

**Every answer is immediate, and says what was asked for rather than what has
finished.** A stop is not over when the reply goes out; it ends when the unit's
cgroup empties. Holding the connection open until then would make the one
socket that has to stay responsive wait on the slowest thing on the machine.

**`reload` applies to units that are not running.** A unit that is up keeps the
definition it was started with until it stops — rewriting it underneath a
running process would describe something that is not what is running. A socket
unit is not re-bound either: its descriptors were bound and registered with
epoll once, at boot.

## User managers

A desktop expects services that run as the logged-in user rather than as a
system account: an audio server and its session manager, portals, agents.
They belong to one user, they need that user's session — its runtime
directory and its bus — and they should stop when the user is done.

**The same supervisor, run by the user.** `oxinit --user` is the `oxinit`
binary with a different entry point, not a second program. Units, the graph,
the state machine and restart policy, timers, socket activation, `sd_notify`,
the control protocol and log pipes are all the same code, so a user unit means
exactly what the same file means to PID 1, and the rules the crate holds
itself to apply to it unchanged. A separate binary would be a second copy of
the event loop, and the copy is what would drift.

What differs, and why:

| | PID 1 | `oxinit --user` |
|---|---|---|
| Runs as | root, pid 1 | the user; refused as root, and as pid 1 |
| Mounts, console, hostname, environment detection | yes | none: not its machine |
| Sockets | `/run/oxinit/` | `$XDG_RUNTIME_DIR/oxinit/`, `0700` |
| Units | `/usr/lib/oxinit/units`, `/etc/oxinit/units` | `/usr/lib/oxinit/user-units`, `/etc/oxinit/user-units`, `$XDG_CONFIG_HOME/oxinit/user-units` |
| `user`, `tty` | as specified | refused at load; every service runs as the user, `%u` is the user |
| cgroups | the hierarchy | its own cgroup's subtree if delegated to the user; otherwise none |
| Orphans | reparented to it | reparented to it: it is a child subreaper |
| Stop signals | power off, reboot, halt | stop every unit and exit; `SIGHUP` too |
| End of a shutdown | `reboot(2)` | exit 0 |
| Loop cannot continue | console shell, never exits | exit 1 |
| Hardware watchdog | if configured | never |

*`user` refused rather than ignored*, because a user manager has no one else
to run a service as, and a unit that says `user = "root"` and silently gets
the user is a unit that does not do what it says. *`tty` refused* because the
terminal belongs to the session, and a service claiming it would take it from
the user's own shell.

*cgroups only if delegated.* A user manager can only create cgroups under one
it may write to, which means something above it chowned one to the user.
systemd-logind does, and so does hideOS's hidelogin; under a login manager
that does not there are none, and that is PID 1's own degraded mode: every
service runs, and what needs a cgroup — `[resources]`, `forking` readiness,
`cgroup.kill` — fails on the unit that asked for it, saying why. Being a subreaper keeps the rest of the
supervision honest without one: a daemon that double-forks is still this
manager's child to reap.

*Exit, not a shell,* when the loop breaks — see [Failure policy](#failure-policy).
Its services are left running, reparented upward; stopping them would need
the loop that just failed.

**One per user, and the control socket is the lock.** A second `oxinit
--user` for the same user — a second session — first connects to the control
socket. If a manager answers, it says so and exits 0: the services that
session wants are already running. A socket file nobody answers on is a
manager that died, and is replaced.

**It manages services, not sessions.** oxinit does not manage logins, so it
does not decide when a user manager starts or stops: whatever starts the
session starts it, with the session's environment, and signals it when the
session ends — `SIGTERM` or `SIGHUP`. It needs `XDG_RUNTIME_DIR` (a login
session has it from `pam_elogind`, `pam_rundir` or `pam_systemd`) and `HOME`.
Its services inherit its environment minus the protocol variables, as system
services inherit PID 1's, so it should be started after the session bus
exists and with `DBUS_SESSION_BUS_ADDRESS` set.

A user manager without a session — services that outlive logout — is a system
unit with `user = "<name>"` running `oxinit --user` with those two variables
set. That is how the test image runs one.

**Logs.** `output = "log"` works as it does for PID 1, with `oxlogd --user` as
one of the user's own units: the socket is under the runtime directory and the
files are `$XDG_STATE_HOME/oxinit/log/<unit>.log`, where `oxctl --user logs`
reads them. State rather than cache, because logs are worth keeping across a
reboot.

**`oxctl --user`** talks to the calling user's manager. The socket is `0600`
in a `0700` directory owned by the user — the same authorization story as
PID 1's, one level down: access to it is control of that user's services.

`oxinit-paths` resolves where all of this is, for either scope, from an
environment it is handed; `oxinit-unit` holds the user unit directories and
the user-scope rules. Both are host-tested.

**Open, and not built.** Each of these is a decision, not a gap in the code
above:

- **Proposed:** *Several sessions of one user.* The first session's manager
  serves the second, but the first session ending stops it. Counting sessions
  is a login manager's knowledge, not a service manager's — the shape is a
  small launcher that a PAM session hook talks to, as Chimera Linux's
  turnstile does — and it belongs outside oxinit.
- **Proposed:** *Delegation.* PID 1 could chown a cgroup to the user for a
  system unit that asks for it, which would give the "user manager as a
  system unit" form above full cgroup support. It needs a unit key, which is
  a unit-format change with its own design.
- *Environment set after start.* A variable the session creates after the
  manager started — `WAYLAND_DISPLAY` — is not seen by its services. systemd's
  answer is an `import-environment` request; oxinit has no such request yet,
  and adding one is a protocol change.

## Workspace layout

```
oxinit/
├─ Cargo.toml            # workspace
├─ crates/
│  ├─ oxinit/            # PID 1 binary
│  ├─ oxctl/             # CLI client
│  ├─ oxlogd/            # log writer
│  ├─ oxinit-unit/       # unit parsing + validation
│  ├─ oxinit-graph/      # dependency resolution
│  ├─ oxinit-service/    # service state machine, restart policy
│  ├─ oxinit-cgroup/     # cgroup v2
│  ├─ oxinit-user/       # /etc/passwd and /etc/group
│  ├─ oxinit-ipc/        # control protocol types
│  ├─ oxinit-log/        # record format, rotation policy, paths
│  ├─ oxinit-paths/      # where the sockets and logs are, system and user
│  ├─ oxinit-timer/      # schedules and calendar arithmetic
│  ├─ oxinit-watchdog/   # hardware watchdog configuration and policy
│  ├─ notify-probe/      # test fixture: a service that speaks sd_notify
│  ├─ listen-probe/      # test fixture: a socket-activated service
│  └─ xtask/             # build and boot automation
├─ docs/
└─ units/               # the test image's unit files
```

`oxctl` and `oxinit-ipc` arrive in M5. Everything else exists.

Every library crate is testable on any host, and that is the point of the
split. The `oxinit` crate refuses to compile off Linux, so anything placed in
it is unreachable from a host test suite — which means anything that can be
tested without a kernel should not be in it.

- `oxinit-unit`, `oxinit-graph`, `oxinit-service` have no Linux dependencies at
  all. The parser, the graph, and the restart policy are where the logic errors
  are.
- `oxinit-cgroup` is `std::fs` and nothing more, because a cgroup is a
  directory of small text files. The layout, every value written to a limit
  file, and every value parsed back out are exercised against a temporary
  directory. What genuinely needs a kernel — the `EPOLLPRI` registration, the
  `pre_exec` write — is what stayed behind.
- `oxinit-user` is text parsing. Getting a uid wrong is a privilege bug, so the
  parsing is separated from the `setuid` that consumes it and tested on its
  own.
- `oxinit-timer` takes the current time as an argument and returns a delay.
  Nothing about "when does this next fire" needs a clock to test, and getting
  it wrong means a job that runs twice, at the wrong hour, or never.
- `oxinit-log` is where a log line is decided to be a log line: splitting a
  read into records, bounding one that never ends, and choosing when to rotate.
  All three programs agree on it because all three depend on it, and none of it
  needs a descriptor to test.
- `oxinit-paths` is where every socket and log directory is, for PID 1 and for
  a user manager. All three programs depend on it, and so do the crates whose
  constants used to be the only definition.
- `oxinit-watchdog` decides when the hardware watchdog is written to, when it
  stops being written to, and what happens to it at shutdown. A mistake there
  resets a working machine or fails to reset a hung one, and neither is
  something to find out on hardware.

## Development loop

`cargo xtask boot`:

1. Builds `oxinit` for `x86_64-unknown-linux-musl`, statically linked.
2. Packs a cpio initramfs — the binary at `/init`, and nothing else unless
   `--shell PATH` adds a statically linked shell at `/bin/sh`. Without one the
   image boots and exercises the mount, console, signalfd, and reap paths, but
   oxinit has no shell to supervise and logs a spawn failure.
3. Boots it:

```bash
qemu-system-x86_64 -kernel target/vmlinuz-x86_64 \
  -initrd target/oxinit-x86_64.cpio.gz -nographic -append "console=ttyS0"
```

Edit to boot is a few seconds. `-nographic` puts the guest's serial console on
the terminal, which is why the boot sequence wires stdio to `/dev/console`.
`Ctrl-A X` exits QEMU.

## Platform support

- **MSRV** — stable minus two releases. No nightly features.
- **Targets** — `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
  Both are built and booted by `cargo xtask test-boot --arch all`, which is
  what makes "supported" a statement about something that has been run.
- **Kernel** — 5.14 or later, for `cgroup.kill`. cgroup v2 must be available;
  the legacy v1 hierarchy is not supported.

## Testing

- **Unit tests** in every library crate, run on the host. Parser round-trips,
  invalid-input rejection, cycle detection, ordering correctness, restart and
  stop policy, cgroup layout and file formats, user resolution.
- **Integration tests** boot QEMU and assert against serial output.
  `cargo xtask test-boot` builds the image, boots it with a timeout, captures
  the serial log, and matches expected lines. A test that hangs fails on the
  timeout rather than blocking forever.
- **Container tests** are the same thing for a runtime that is not QEMU.
  `cargo xtask container` packs the *same staged root filesystem* as a `FROM
  scratch` image, runs it, waits for the boot, asks the runtime to stop it the
  way an operator would, and asserts on the log and the exit code. One tree,
  two ways of packing it: a container test running a different image from the
  QEMU test would not be testing the same thing.

  The exit code is the assertion that matters. `SIGKILL` after a grace period
  is 137, and every `docker stop` produced it until PID 1 both handled
  `SIGTERM` and exited afterwards.
- **A hardware watchdog.** `cargo xtask test-watchdog` boots with QEMU's
  i6300esb twice. Once fed for several timeouts and then halted, and still
  running long after the halt — which only a magic close explains, because
  `-no-reboot` turns the watchdog's reset into QEMU exiting. Once with a boot
  unit that fails, a deadline shortened from the kernel command line, and a
  machine that is reset. The driver is a module in the kernel it boots, loaded
  by a unit, so the device appearing late is exercised too.
- **A real userspace.** `cargo xtask test-distro` runs the same units against
  a distribution's own root filesystem rather than a hand-assembled one, which
  is the only test in which the services oxinit execs are dynamically linked
  binaries that have to find their interpreter. That goes through
  `sys::raw::Image`, and nothing else had reached it with anything but a
  static binary.

  It arrives as an initramfs rather than a disk, and that is a property of the
  boot chain rather than a shortcut: a distribution kernel builds its
  filesystems and disk drivers as modules, which is what its initramfs loads
  before it `switch_root`s. oxinit does not `switch_root`, so it is either
  what that initramfs hands over to, or the initramfs itself.
