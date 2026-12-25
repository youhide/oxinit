//! Build and boot automation.
//!
//! `cargo xtask boot` builds a static `oxinit`, packs it into a single-file
//! cpio initramfs, and boots it under QEMU. Edit to boot is a few seconds.
//!
//! This runs on the developer's machine. The rules that apply to the `oxinit`
//! crate — no panic, no unsafe, no async — do not apply here.

#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A target oxinit is built and booted for.
///
/// Both are claimed as supported. Until M9 only one had ever been compiled,
/// which is the difference between a supported target and an assumed one.
#[derive(Clone, Copy)]
struct Arch {
    /// What `--arch` takes, and what `$OXINIT_KERNEL_<ARCH>` is named after.
    name: &'static str,
    target: &'static str,
    qemu: &'static str,
    /// Extra QEMU arguments. x86_64 has a default machine that boots a kernel;
    /// aarch64 has no such thing — `virt` is the board QEMU invented for
    /// exactly this, and without `-cpu` it defaults to one the kernel will not
    /// run on.
    machine: &'static [&'static str],
    /// What the kernel calls the serial port it is told to use. Getting this
    /// wrong produces a boot with no output at all and nothing to say why.
    console: &'static str,
    /// How long `test-boot` waits. Emulating a foreign architecture has no
    /// hardware acceleration to fall back on, and the whole boot runs through
    /// QEMU's JIT.
    timeout: u32,
}

const ARCHES: &[Arch] = &[
    Arch {
        name: "x86_64",
        target: "x86_64-unknown-linux-musl",
        qemu: "qemu-system-x86_64",
        machine: &[],
        console: "ttyS0",
        timeout: 90,
    },
    Arch {
        name: "aarch64",
        target: "aarch64-unknown-linux-musl",
        qemu: "qemu-system-aarch64",
        machine: &["-M", "virt", "-cpu", "cortex-a57"],
        console: "ttyAMA0",
        timeout: 300,
    },
];

/// `--arch NAME`, then `$OXINIT_ARCH`, then the host's own if it is one of
/// them, then x86_64.
fn find_arch(args: &[String]) -> Result<Arch, String> {
    let wanted = match flag(args, "--arch")? {
        Some(name) => name.to_owned(),
        None => env::var("OXINIT_ARCH").unwrap_or_else(|_| default_arch().to_owned()),
    };

    ARCHES
        .iter()
        .find(|arch| arch.name == wanted)
        .copied()
        .ok_or_else(|| {
            let known: Vec<&str> = ARCHES.iter().map(|arch| arch.name).collect();
            format!("unknown --arch `{wanted}`; known: {}", known.join(", "))
        })
}

/// Building for the host's own architecture is what a developer means by
/// nothing, and it is the one QEMU can accelerate.
fn default_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    }
}

fn main() {
    let mut args = env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();

    let result = match cmd.as_str() {
        "boot" => boot(&rest),
        "build" => find_arch(&rest)
            .and_then(build)
            .map(|path| println!("{}", path.display())),
        "image" => find_arch(&rest)
            .and_then(|arch| image(arch, &rest, false))
            .map(|path| println!("{}", path.display())),
        "test-boot" => test_boot_all(&rest),
        "container" => container(&rest),
        "demo" => demo(&rest),
        "test-demo" => test_demo(&rest),
        "test-distro" => test_distro(&rest),
        "test-watchdog" => test_watchdog(&rest),
        "fetch" => fetch(&rest),
        "" | "help" | "--help" | "-h" => {
            usage();
            Ok(())
        }
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    };

    if let Err(message) = result {
        eprintln!("xtask: {message}");
        std::process::exit(1);
    }
}

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  build      build oxinit for x86_64-unknown-linux-musl
  image      build and pack an initramfs, printing its path; does not boot
  boot       build, pack an initramfs, and boot it under QEMU
  test-boot  boot with a timeout and assert on the serial log
  container  build a container image, run it, and assert on its output
  demo       build the demo image and run it, the way the README says to
  test-demo  build the demo image and check every claim the README makes
  test-distro
             boot a real distribution userspace and assert on the serial log
  test-watchdog
             boot with QEMU's i6300esb: fed until a halt that disarms it,
             then a boot that never confirms itself and is reset
  fetch      download the kernel and busybox a boot needs, into target/

options:
  --arch NAME     x86_64 (default), aarch64, or `all` for test-boot, which
                  boots every supported target in turn. Both are supported
                  targets; the host's own is the one QEMU can accelerate.

boot options:
  --kernel PATH   kernel image; falls back to $OXINIT_KERNEL_<ARCH>, then
                  $OXINIT_KERNEL, then target/vmlinuz-<arch>
  --shell PATH    statically linked shell to place at /bin/sh, normally
                  busybox; falls back to $OXINIT_SHELL_<ARCH>, then
                  $OXINIT_SHELL. It has to match --arch. Without one, the
                  image holds only /init and oxinit has no shell to spawn.

container options:
  --engine NAME   docker (default) or podman
  --privileged    run with full capabilities and a writable cgroupfs, and
                  additionally assert that cgroups work

Ctrl-A X exits QEMU.";

fn usage() {
    println!("{USAGE}");
}

/// Build a static `oxinit` and return the path to the binary.
fn build(arch: Arch) -> Result<PathBuf, String> {
    build_package(arch, "oxinit")
}

fn build_package(arch: Arch, package: &str) -> Result<PathBuf, String> {
    run(Command::new(cargo())
        .args(["build", "--release", "--target", arch.target, "-p", package])
        .current_dir(root()))?;

    let binary = root()
        .join("target")
        .join(arch.target)
        .join("release")
        .join(package);
    if !binary.exists() {
        return Err(format!("expected a binary at {}", binary.display()));
    }
    Ok(binary)
}

/// Build and pack, without booting. Used by `boot`, and on its own by anything
/// that wants to drive QEMU itself.
fn image(arch: Arch, args: &[String], test: bool) -> Result<PathBuf, String> {
    let shell = find_shell(arch, args)?;
    let binary = build(arch)?;
    pack_initramfs(arch, &binary, shell.as_deref(), test)
}

fn boot(args: &[String]) -> Result<(), String> {
    let arch = find_arch(args)?;
    let kernel = find_kernel(arch, args)?;
    let image = image(arch, args, false)?;

    println!(
        "xtask: booting {} on {} with {}",
        image.display(),
        arch.name,
        kernel.display()
    );
    println!("xtask: Ctrl-A X to exit QEMU");

    let mut command = Command::new(arch.qemu);
    command.args(arch.machine).args([
        "-kernel".as_ref(),
        kernel.as_os_str(),
        "-initrd".as_ref(),
        image.as_os_str(),
        "-nographic".as_ref(),
        "-m".as_ref(),
        "512".as_ref(),
        "-append".as_ref(),
        format!("console={}", arch.console).as_ref(),
    ]);

    run(&mut command)
}

/// Lines the serial log must contain, and what each one proves.
///
/// One per thing that has been claimed to work, so a regression fails here
/// rather than in a boot someone happens to be watching. They are matched as
/// substrings, not equality: pids and byte counts change every boot, and
/// asserting on them would make the test fail for being alive.
const EXPECTED: &[(&str, &str)] = &[
    ("Run /init as init process", "the kernel reached oxinit"),
    (
        "oxinit-m1: banner on",
        "M1: units load and specifiers expand",
    ),
    ("oxinit: reached target default", "M1: the graph resolved"),
    ("is ready", "M2: sd_notify readiness"),
    ("missed its watchdog deadline", "M2: the watchdog fires"),
    (
        "uid=65534(nobody)",
        "M3: privilege drop, with supplementary groups",
    ),
    ("groups=900(oxinit)", "M3: setgroups, not just setgid"),
    (
        "forked and is ready",
        "M3: forking readiness from cgroup.populated",
    ),
    ("limited: memory", "M3: memory.current and pids.current"),
    ("0::/init.scope", "M5: PID 1 parked before delegation"),
    (
        "did not stop in time; killing its cgroup",
        "M3: escalation to cgroup.kill",
    ),
    (
        "listening for echo-socket on /run/echo.sock",
        "M4: sockets bind before anything starts",
    ),
    ("LISTEN_PID=", "M4: descriptor passing"),
    (
        "is mine, serving `echo-socket` on fd 3",
        "M4: LISTEN_FDNAMES",
    ),
    ("got \"echo: hello\"", "M4: an activated service answered"),
    (
        "listening for knock-socket on /run/knock.sock",
        "M14: a datagram socket binds",
    ),
    (
        "datagram on `knock-socket`, got \"knock\"",
        "M14: and a datagram activates the service, which reads what woke it",
    ),
    (
        "oxinit: logs: shipper connected",
        "M7: oxlogd took the log socket",
    ),
    (
        "chatty.log: seen-out",
        "M7: a service's stdout landed in its own file, timestamped",
    ),
    (
        "chatty.log: seen-err",
        "M7: and its stderr, in the order it was written",
    ),
    (
        "chatty.log: seen-last",
        "M7: including the last line before it exited",
    ),
    (
        "oxinit: tick-timer will start stamp in 2s",
        "M8: a timer arms with on-boot",
    ),
    (
        "oxinit: nightly will start stamp at ",
        "M14: a calendar schedule arms at a wall-clock moment, not in a delay",
    ),
    (
        "oxinit: tick-timer elapsed; starting stamp",
        "M8: and fires",
    ),
    ("oxinit-m8: stamp fired", "M8: the service it named ran"),
    (
        "requires `broken`, which failed; not starting",
        "M11: a failed requirement fails the unit that needed it",
    ),
    (
        "beta conflicts with alpha; stopping it",
        "M11: conflicts is enforced, and symmetric — alpha never mentions beta",
    ),
    (
        "oxinit: started beta",
        "M11: and the excluding unit came up",
    ),
    (
        "oxinit: tick-timer will start stamp in 3s",
        "M8: and re-arms with interval, so it fires again",
    ),
    (
        "flaky exited with status 1, restarting in 200ms (restart 1)",
        "M13: the restart policy fires, from the first failure",
    ),
    (
        "restarting in 400ms (restart 2)",
        "M13: and the backoff doubles",
    ),
    (
        "restarting in 800ms (restart 3)",
        "M13: and keeps doubling, which nothing had ever run",
    ),
    (
        "signalled terminated abnormally, restarting in",
        "M13: on-abnormal sees a signal death as abnormal",
    ),
    (
        "oxinit: started signalled as pid",
        "M13: and restarts for it",
    ),
    (
        "hangs-back missed its watchdog deadline",
        "M13: a watchdog miss",
    ),
    (
        "hangs-back stopped, restarting in",
        "M13: takes the restart policy, unlike a requested stop",
    ),
    (
        "oxinit-m13: specifiers.service runs as nobody",
        "M13: %N and %u expand against a running machine",
    ),
    ("reloaded", "M5: oxctl reload, which no boot had ever run"),
    (
        concat!("oxinit-version: oxinit ", env!("CARGO_PKG_VERSION")),
        "oxctl version, answered by the oxinit that runs",
    ),
    (
        "oxinit: the user manager for nobody, units from",
        "M18: a user manager started, for the user it runs as",
    ),
    (
        "oxinit-user: nobody is nobody",
        "M18: a user unit ran as the manager's user, and %u is that user",
    ),
    (
        "oxinit: user-probe is ready",
        "M18: sd_notify reached the user manager's own socket",
    ),
    (
        "oxinit: the user manager for nobody: everything stopped; exiting",
        "M18: a user manager stops its units and exits when asked to",
    ),
    (
        "lingers stopped; not restarting, the machine is going down",
        "M16: a stop that completes mid-shutdown does not take the restart \
         policy, which used to hang PID 1 until the whole-shutdown deadline",
    ),
    (
        "oxinit-leaf: moved, below it may use cpuset cpu io memory pids",
        "every controller a unit can hand on reaches its cgroup",
    ),
    (
        "oxinit-leaf: files open: 1024, up to 524288",
        "a service may ask for more open files than the kernel's 4096",
    ),
    (
        "oxinit-leaf: asked to stop",
        "a service in a cgroup below its unit's gets SIGTERM, not only \
         `cgroup.kill` at `stop-sec`",
    ),
    (
        "oxinit: divided: killing what its last run left in its cgroup",
        "a killed service's cgroups below its own are cleared for a restart",
    ),
    (
        "oxinit-divided: back, found left: []",
        "and it comes back, to a cgroup as it was the first time",
    ),
    (
        "oxinit-remains: started in remains.service/daemon",
        "`subgroup` is where a service starts",
    ),
    (
        "oxinit-remains: back in remains.service/daemon, beside box/theirs/below, handing on memory",
        "and where it starts again beside a cgroup its manager cannot remove",
    ),
    ("oxinit-remains: asked to stop", "and where a stop finds it"),
    (
        "ticker is running already",
        "a start of a service that is up does not spawn a second one",
    ),
    (
        "oxinit: shutting down to power off",
        "M5: SIGTERM is handled",
    ),
    (
        "oxinit: syncing",
        "M5: the machine flushes before going down",
    ),
    ("oxinit: power off", "M5: reboot(2) with the right command"),
];

/// Lines that must appear, in this order relative to each other.
///
/// Only checkable where the log is one stream. See the container suite, which
/// passes an empty sequence for that reason.
///
/// "A before B" is not something substring matching can say, and it is the
/// only thing that distinguishes `after` gating a start from `after` merely
/// deciding what order starts were issued in. Both lines are present either
/// way; only the sequence says the waiting happened.
const SEQUENCE: &[(&str, &str, &str)] = &[
    (
        "oxinit: slow did not start in time",
        "oxinit-m11: patient started",
        "M11: `after` waits for activation to finish, not just for a start to be issued",
    ),
    (
        "oxinit: the user manager for nobody: everything stopped; exiting",
        "oxinit: syncing",
        "M18: the user manager is gone before the machine goes down",
    ),
];

/// Lines that must not appear. A boot that logs one of these has failed even
/// if everything else is present.
///
/// "can't access tty" is busybox reporting that it has no controlling
/// terminal, which is what `tty = true` on the console unit exists to prevent.
/// It is asserted as an absence because there is no line to assert on when it
/// works — a shell with job control simply does not mention it.
/// "chatty-out" is the other half of the log assertions. The `logged` unit
/// rewrites it to "seen-out" as it reads it back out of the file, so the
/// original token reaching the serial log at all means a service that declared
/// `output = "log"` wrote to the console instead.
const FORBIDDEN: &[&str] = &["panicked", "Kernel panic", "can't access tty", "chatty-out"];

/// `--arch all` boots every supported target, one after the other.
///
/// The point of the milestone that added it: "supported" is a claim about
/// something that has been run, and one command that runs all of them is what
/// keeps that true. Sequential rather than concurrent — two emulated machines
/// on one host contend for the same cores and neither result means anything
/// about the other.
fn test_boot_all(args: &[String]) -> Result<(), String> {
    if flag(args, "--arch")? != Some("all") {
        return test_boot(find_arch(args)?, args);
    }

    // A kernel and a shell are each for one architecture, so a single value
    // cannot mean anything across all of them. Refused rather than applied to
    // the first and silently wrong for the rest.
    for name in ["--kernel", "--shell"] {
        if flag(args, name)?.is_some() {
            return Err(format!(
                "{name} names one architecture's file; with `--arch all` use \
                 $OXINIT_KERNEL_<ARCH> and $OXINIT_SHELL_<ARCH>, or the \
                 defaults under target/"
            ));
        }
    }

    let mut failures = Vec::new();
    for arch in ARCHES {
        println!("\nxtask: === {} ===", arch.name);
        if let Err(e) = test_boot(*arch, args) {
            failures.push(format!("{}: {e}", arch.name));
        }
    }

    if failures.is_empty() {
        println!("\nxtask: every architecture booted");
        return Ok(());
    }

    Err(failures.join("\n"))
}

/// Boot under QEMU, with a timeout, and assert on what came out of the serial
/// port.
fn test_boot(arch: Arch, args: &[String]) -> Result<(), String> {
    let kernel = find_kernel(arch, args)?;
    let image = image(arch, args, true)?;

    let log = root().join(format!("target/test-boot-{}.log", arch.name));
    let _ = fs::remove_file(&log);

    println!(
        "xtask: booting {} with a {}s limit, logging to {}",
        arch.name,
        arch.timeout,
        log.display()
    );

    // `-serial file:` rather than -nographic, so the log is a file this can
    // read rather than this process's own stdout. `-display none` keeps QEMU
    // from opening a window on a developer's machine.
    let mut child = Command::new(arch.qemu)
        .args(arch.machine)
        .args([
            "-kernel".as_ref(),
            kernel.as_os_str(),
            "-initrd".as_ref(),
            image.as_os_str(),
            "-display".as_ref(),
            "none".as_ref(),
            "-serial".as_ref(),
            format!("file:{}", log.display()).as_ref(),
            "-append".as_ref(),
            // `--version` and `-V`: words the kernel does not know, so it
            // hands them to init, which must boot rather than print its
            // version and return — a regression test, by being there.
            format!("console={} --version -V", arch.console).as_ref(),
            "-m".as_ref(),
            "512".as_ref(),
        ])
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                format!("{} not found; is it installed?", arch.qemu)
            }
            _ => format!("run {}: {e}", arch.qemu),
        })?;

    let clean = wait_for(&mut child, arch.timeout)?;
    let text = fs::read_to_string(&log).map_err(|e| format!("read {}: {e}", log.display()))?;

    let failures = if clean {
        Vec::new()
    } else {
        vec![format!(
            "qemu had to be killed after {}s: the machine never powered off",
            arch.timeout
        )]
    };

    check(&text, EXPECTED, FORBIDDEN, SEQUENCE, failures)?;

    println!("\nxtask: === a console that is hung up ===");
    dead_console(arch, args, &kernel)
}

/// Boot with oxinit's stdio on a terminal, end the session on that terminal,
/// and power off.
///
/// The kernel hangs a terminal up when its session's leader exits, and every
/// write to it after that fails. `/dev/console`, which the kernel hands to
/// init, is exempt, so the boot above cannot see this: it takes an init that
/// was started on the terminal itself, as one is where the screen stands in
/// for a serial port that is not there. oxinit panicked in the shutdown.
fn dead_console(arch: Arch, args: &[String], kernel: &Path) -> Result<(), String> {
    let shell = find_shell(arch, args)?
        .ok_or("this boot needs busybox: run `cargo xtask fetch` or pass --shell PATH")?;
    let binary = build(arch)?;
    let staging = stage_units(arch, &binary, Some(&shell), false, "dead-console")?;

    let tty = format!("/dev/{}", arch.console);
    let first = staging.join("bin/on-the-terminal");
    fs::write(
        &first,
        format!(
            "#!/bin/sh\n/bin/sh -c 'busybox mount -t devtmpfs dev /dev'\n\
             exec /init <{tty} >{tty} 2>&1\n"
        ),
    )
    .map_err(|e| format!("write {}: {e}", first.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&first, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", first.display()))?;
    }

    let units = staging.join("etc/oxinit/units");
    fs::create_dir_all(&units).map_err(|e| format!("create {}: {e}", units.display()))?;
    let files = [
        (
            "default.toml",
            "[unit]\nwants = [\"session\", \"end\"]\n\n[target]\n",
        ),
        // The session's leader, with the terminal as its controlling one.
        // It stays a second: gone at once, it could take the terminal away
        // before the line that says it was started.
        (
            "session.toml",
            "[service]\ntype = \"oneshot\"\nexec = \"/bin/sleep 1\"\ntty = true\n",
        ),
        (
            "end.toml",
            "[unit]\nafter = [\"session\"]\n\n\
             [service]\nexec = '/bin/sh -c \"/bin/sleep 2; /bin/kill -TERM 1\"'\n",
        ),
    ];
    for (name, text) in files {
        fs::write(units.join(name), text).map_err(|e| format!("write {name}: {e}"))?;
    }

    let image = root().join(format!("target/oxinit-dead-console-{}.cpio.gz", arch.name));
    let script = format!(
        "cd {} && find . | cpio --quiet -o -H newc | gzip -9 > {}",
        shell_quote(&staging),
        shell_quote(&image),
    );
    run(Command::new("sh").arg("-c").arg(script))?;

    let log = root().join(format!("target/test-dead-console-{}.log", arch.name));
    let _ = fs::remove_file(&log);
    let mut child = Command::new(arch.qemu)
        .args(arch.machine)
        .args([
            "-kernel".as_ref(),
            kernel.as_os_str(),
            "-initrd".as_ref(),
            image.as_os_str(),
            "-display".as_ref(),
            "none".as_ref(),
            "-serial".as_ref(),
            format!("file:{}", log.display()).as_ref(),
            "-append".as_ref(),
            format!("console={} rdinit=/bin/on-the-terminal", arch.console).as_ref(),
            "-m".as_ref(),
            "512".as_ref(),
        ])
        .spawn()
        .map_err(|e| format!("run {}: {e}", arch.qemu))?;

    let clean = wait_for(&mut child, arch.timeout)?;
    let text = fs::read_to_string(&log).map_err(|e| format!("read {}: {e}", log.display()))?;
    let failures = if clean {
        Vec::new()
    } else {
        vec![format!(
            "qemu had to be killed after {}s: the machine never powered off",
            arch.timeout
        )]
    };
    check(
        &text,
        &[
            ("oxinit: started session", "the terminal worked at first"),
            // The kernel's own line, which does not go through the terminal.
            ("reboot: Power down", "the machine powered off without it"),
        ],
        // oxinit's own last line arriving would mean that nothing was hung up.
        &["Kernel panic", "oxinit: power off"],
        &[],
        failures,
    )
}

/// Wait for QEMU, killing it if it overruns. `true` if it exited on its own,
/// which for this image means oxinit powered the machine off.
fn wait_for(child: &mut std::process::Child, seconds: u32) -> Result<bool, String> {
    for _ in 0..seconds * 10 {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => return Err(format!("wait for qemu: {e}")),
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    Ok(false)
}

/// Compare a log against what it has to contain and what it must not.
///
/// `failures` is what the caller already knows went wrong — a machine that
/// never powered off, a container the runtime had to kill — carried in so that
/// one report covers everything rather than the caller printing half of it.
fn check(
    text: &str,
    expected: &[(&str, &str)],
    forbidden: &[&str],
    sequence: &[(&str, &str, &str)],
    mut failures: Vec<String>,
) -> Result<(), String> {
    for (needle, proves) in expected {
        if text.contains(needle) {
            println!("  ok    {proves}");
        } else {
            failures.push(format!("missing `{needle}` — {proves}"));
        }
    }

    for needle in forbidden {
        if text.contains(needle) {
            failures.push(format!("log contains `{needle}`"));
        }
    }

    for (first, second, proves) in sequence {
        match (text.find(first), text.find(second)) {
            (Some(a), Some(b)) if a < b => println!("  ok    {proves}"),
            (Some(_), Some(_)) => {
                failures.push(format!("`{second}` came before `{first}` — {proves}"));
            }
            _ => failures.push(format!(
                "`{first}` and `{second}` are not both present — {proves}"
            )),
        }
    }

    if failures.is_empty() {
        println!("xtask: {} checks passed", expected.len());
        return Ok(());
    }

    Err(format!(
        "{} check(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    ))
}

/// The distribution the boot artifacts come from.
///
/// Pinned to a release rather than tracking edge: a kernel is half of what a
/// boot result is attributable to, and "whatever was current that week" is not
/// an attribution.
const ALPINE: &str = "v3.22";
const MIRROR: &str = "https://dl-cdn.alpinelinux.org/alpine";

/// Download the kernel and the shell a boot needs, into `target/`.
///
/// `xtask` looks for `target/vmlinuz-<arch>` and `target/busybox-<arch>`, and
/// before this existed every contributor and every CI run had to find them
/// themselves — which meant the documented setup was a paragraph of prose
/// about where Alpine keeps things.
///
/// Alpine because it publishes both architectures in the same layout, ships a
/// statically linked busybox as a package, and builds a kernel small enough to
/// download on every cache miss.
fn fetch(args: &[String]) -> Result<(), String> {
    let arch = find_arch(args)?;
    let target = root().join("target");
    fs::create_dir_all(&target).map_err(|e| format!("create {}: {e}", target.display()))?;

    let kernel = target.join(format!("vmlinuz-{}", arch.name));
    if kernel.exists() {
        println!("xtask: {} is already here", kernel.display());
    } else {
        let url = format!(
            "{MIRROR}/{ALPINE}/releases/{}/netboot/vmlinuz-lts",
            arch.name
        );
        println!("xtask: fetching {url}");
        download(&url, &kernel)?;
    }

    let shell = target.join(format!("busybox-{}", arch.name));
    if shell.exists() {
        println!("xtask: {} is already here", shell.display());
        return Ok(());
    }

    // The package name carries its version, and the version moves. Read the
    // index rather than pinning a filename that goes stale on the next
    // point release.
    let index = format!("{MIRROR}/{ALPINE}/main/{}/", arch.name);
    let listing = capture("curl", &["-sfL", &index])?;

    let package = listing
        .match_indices("busybox-static-")
        .find_map(|(at, _)| {
            let rest = listing.get(at..)?;
            let end = rest.find(".apk")? + ".apk".len();
            rest.get(..end)
        })
        .ok_or_else(|| format!("no busybox-static package listed at {index}"))?;

    let url = format!("{index}{package}");
    println!("xtask: fetching {url}");

    let apk = target.join("busybox-static.apk");
    download(&url, &apk)?;

    // An apk is a gzipped tar, and the one file wanted out of it is the
    // statically linked binary.
    run(Command::new("tar")
        .args(["xzf", &apk.to_string_lossy(), "bin/busybox.static"])
        .current_dir(&target))?;

    fs::rename(target.join("bin/busybox.static"), &shell)
        .map_err(|e| format!("move busybox.static: {e}"))?;
    let _ = fs::remove_dir(target.join("bin"));
    let _ = fs::remove_file(&apk);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", shell.display()))?;
    }

    println!("xtask: {} ready", shell.display());
    Ok(())
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    run(Command::new("curl").args(["-sfL".as_ref(), "-o".as_ref(), to.as_os_str(), url.as_ref()]))
}

/// Run something and return its standard output.
fn capture(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("run {program}: {e}"))?;

    if !out.status.success() {
        return Err(format!("{program} failed with {}", out.status));
    }

    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The distribution the userspace comes from.
///
/// Pinned, because "whatever :latest is today" is not something a test result
/// can be attributed to.
const DISTRO_IMAGE: &str = "alpine:3.22";

/// On top of [`EXPECTED`], which the distro image runs unchanged — the same
/// units, the same twenty-six claims, against a userspace this project did not
/// assemble.
const EXPECTED_DISTRO: &[(&str, &str)] = &[
    (
        "oxinit-m10: alpine 3.22",
        "M10: the root filesystem is the distribution's, not xtask's",
    ),
    (
        "ld-musl",
        "M10: a service was a dynamically linked binary and found its interpreter",
    ),
];

/// Boot oxinit as `/init` over a real distribution's root filesystem.
///
/// Every image before this one was hand-assembled: one statically linked
/// busybox, a passwd file with two lines in it, and this project's own
/// binaries. So every service oxinit had ever exec'd was static, and lived
/// where xtask had put it.
///
/// Here the root filesystem is Alpine's own, and every service in it is a
/// dynamically linked binary that has to find `/lib/ld-musl-*.so.1` — through
/// `sys::raw::Image`, which builds the child's argv and environment by hand
/// and execs it directly. No previous test reached that with a dynamic binary.
///
/// The image is assembled inside a container rather than on the host, so the
/// root filesystem keeps its ownership and its modes. A cpio packed from a
/// tree unpacked on macOS would have every file owned by whoever ran the test.
///
/// **Not a disk.** Booting a distribution's root from a block device needs a
/// kernel with both a disk driver and a filesystem built in, and Alpine builds
/// all thirty-four of its filesystems as modules — which is what its initramfs
/// exists to load before it `switch_root`s. Doing that here would mean oxinit
/// growing a `switch_root`, and being the thing that pivots the root is a job
/// this project says it does not do. So the distribution's userspace arrives
/// the way oxinit already supports: as the initramfs.
fn test_distro(args: &[String]) -> Result<(), String> {
    let arch = find_arch(args)?;
    let engine = flag(args, "--engine")?.unwrap_or("docker").to_owned();
    let kernel = find_kernel(arch, args)?;

    // No shell: the distribution brings its own, and a busybox from xtask
    // landing on top of Alpine's would be the opposite of the point.
    let binary = build(arch)?;
    let overlay = stage(arch, &binary, None, true)?;

    let name = format!("oxinit-distro-{}.cpio.gz", arch.name);
    let image = root().join("target").join(&name);
    let script = root().join("target/oxinit-distro.sh");
    fs::write(&script, DISTRO_SCRIPT).map_err(|e| format!("write {}: {e}", script.display()))?;

    println!("xtask: assembling a {DISTRO_IMAGE} initramfs with {engine}");
    let argv: Vec<String> = vec![
        "run".to_owned(),
        "--rm".to_owned(),
        "-v".to_owned(),
        format!("{}:/overlay:ro", overlay.display()),
        "-v".to_owned(),
        format!("{}:/build.sh:ro", script.display()),
        "-v".to_owned(),
        format!("{}:/out", root().join("target").display()),
        DISTRO_IMAGE.to_owned(),
        "/bin/sh".to_owned(),
        "/build.sh".to_owned(),
        name.clone(),
    ];

    run(Command::new(&engine).args(&argv))?;

    let log = root().join(format!("target/test-distro-{}.log", arch.name));
    let _ = fs::remove_file(&log);

    println!(
        "xtask: booting {} with a {}s limit, logging to {}",
        arch.name,
        arch.timeout,
        log.display()
    );

    let mut child = Command::new(arch.qemu)
        .args(arch.machine)
        .args([
            "-kernel".as_ref(),
            kernel.as_os_str(),
            "-initrd".as_ref(),
            image.as_os_str(),
            "-display".as_ref(),
            "none".as_ref(),
            "-serial".as_ref(),
            format!("file:{}", log.display()).as_ref(),
            "-append".as_ref(),
            format!("console={}", arch.console).as_ref(),
            "-m".as_ref(),
            "512".as_ref(),
        ])
        .spawn()
        .map_err(|e| format!("run {}: {e}", arch.qemu))?;

    let clean = wait_for(&mut child, arch.timeout)?;
    let text = fs::read_to_string(&log).map_err(|e| format!("read {}: {e}", log.display()))?;

    let failures = if clean {
        Vec::new()
    } else {
        vec![format!(
            "qemu had to be killed after {}s: the machine never powered off",
            arch.timeout
        )]
    };

    let mut expected = EXPECTED.to_vec();
    expected.extend_from_slice(EXPECTED_DISTRO);

    check(&text, &expected, FORBIDDEN, SEQUENCE, failures)
}

/// Assemble the initramfs from inside the distribution's own image.
///
/// Runs as root in the container, so the root filesystem keeps its ownership
/// and its modes — which a tree unpacked on a macOS host would not.
///
/// `/etc/passwd` and `/etc/group` are the distribution's and are left alone,
/// except for the one group the privilege-drop unit needs, which is appended
/// rather than substituted. Overwriting them with xtask's two-line versions
/// would throw away most of what makes this a real userspace.
const DISTRO_SCRIPT: &str = r#"#!/bin/sh
# Written by `cargo xtask test-distro`. Runs inside the distribution's image.
set -e

apk add --no-cache cpio >/dev/null 2>&1

mkdir -p /rootfs
# The distribution's own root, minus the pseudo-filesystems the kernel and
# oxinit provide, and minus the tree being built.
for d in bin etc lib sbin usr var srv media mnt opt home root; do
    [ -e "/$d" ] && cp -a "/$d" /rootfs/
done
mkdir -p /rootfs/proc /rootfs/sys /rootfs/dev /rootfs/run /rootfs/tmp /rootfs/var/log

# oxinit on top. Not /etc/passwd or /etc/group: those are the distribution's.
cp -a /overlay/init /rootfs/init
cp -a /overlay/bin/. /rootfs/bin/
mkdir -p /rootfs/etc/oxinit
cp -a /overlay/etc/oxinit/units /rootfs/etc/oxinit/
cp -a /overlay/etc/oxinit/user-units /rootfs/etc/oxinit/

# The one group the privilege-drop unit needs, added rather than substituted.
echo 'oxinit:x:900:nobody' >> /rootfs/etc/group

# A unit that can only pass on a real userspace: it reads the distribution's
# own release file, and asks the dynamic loader what /bin/sh needs to run.
cat > /rootfs/etc/oxinit/units/userspace.toml <<'UNIT'
# Written by `cargo xtask test-distro`. Not in units/.
[unit]
description = "What userland this is"

[service]
type = "oneshot"
exec = '''/bin/sh -c "/bin/echo oxinit-m10: alpine $(/bin/cat /etc/alpine-release); /usr/bin/ldd /bin/sh"'''
UNIT

sed -i 's|^wants       = \[|wants       = [\n    "userspace",|' /rootfs/etc/oxinit/units/default.toml
grep -q '"userspace"' /rootfs/etc/oxinit/units/default.toml || {
    echo "build.sh: could not pull userspace into default" >&2
    exit 1
}

cd /rootfs
find . | cpio --quiet -o -H newc | gzip -9 > "/out/$1"
echo "build.sh: packed $(find . | wc -l) paths from $(cat /etc/alpine-release)"
"#;

/// A kernel with a hardware watchdog driver, and the driver.
///
/// The netboot kernel `fetch` downloads has the watchdog core built in and
/// every driver as a module, and nothing in a hand-assembled initramfs can
/// load a module it does not have. Alpine's `linux-virt` package carries a
/// kernel and its modules together, so the two always match — which a module
/// from the package next to the netboot kernel would not, because the
/// package moves with point releases and the netboot image does not.
///
/// Extracted inside the distribution's own image, like `test-distro`'s root,
/// and cached under `target/`.
const WATCHDOG_KERNEL_SCRIPT: &str = r#"#!/bin/sh
# Written by `cargo xtask test-watchdog`. Runs inside the distribution's image.
set -e
apk add --no-cache linux-virt >/dev/null
cp /boot/vmlinuz-virt /out/vmlinuz-virt-x86_64
module=$(find /lib/modules -name 'i6300esb.ko*' | head -n 1)
case "$module" in
    *.gz) gunzip -c "$module" > /out/i6300esb-x86_64.ko ;;
    *) cp "$module" /out/i6300esb-x86_64.ko ;;
esac
echo "build.sh: $(ls /lib/modules) with $(basename "$module")"
"#;

fn watchdog_kernel(engine: &str) -> Result<(PathBuf, PathBuf), String> {
    let target = root().join("target");
    let kernel = target.join("vmlinuz-virt-x86_64");
    let module = target.join("i6300esb-x86_64.ko");
    if kernel.exists() && module.exists() {
        return Ok((kernel, module));
    }

    let script = target.join("oxinit-watchdog-kernel.sh");
    fs::write(&script, WATCHDOG_KERNEL_SCRIPT)
        .map_err(|e| format!("write {}: {e}", script.display()))?;

    println!("xtask: fetching linux-virt from {DISTRO_IMAGE} with {engine}");
    // The platform is named because the tag alone resolves to whatever was
    // pulled last, and an aarch64 kernel boots nothing here.
    run(Command::new(engine).args([
        "run".as_ref(),
        "--rm".as_ref(),
        "--platform".as_ref(),
        "linux/amd64".as_ref(),
        "-v".as_ref(),
        format!("{}:/build.sh:ro", script.display()).as_ref(),
        "-v".as_ref(),
        format!("{}:/out", target.display()).as_ref(),
        std::ffi::OsStr::new(DISTRO_IMAGE),
        "/bin/sh".as_ref(),
        "/build.sh".as_ref(),
    ]))?;

    Ok((kernel, module))
}

/// One boot of the watchdog test.
struct WatchdogCase {
    name: &'static str,
    /// `/etc/oxinit/watchdog.toml`.
    config: &'static str,
    /// Appended to the kernel command line.
    cmdline: &'static str,
    /// What the boot unit runs. `/bin/true` confirms the boot; `/bin/false`
    /// is a boot unit that fails, so the boot is never confirmed.
    confirm: &'static str,
    /// The signal that ends the boot, `seconds` after the boot unit.
    end: (&'static str, u32),
    expected: &'static [(&'static str, &'static str)],
    forbidden: &'static [&'static str],
    /// What QEMU has to do for the case to pass.
    outcome: Outcome,
}

#[derive(Clone, Copy)]
enum Outcome {
    /// Still running this many seconds after this line reached the log. A
    /// watchdog left armed would have reset it — and `-no-reboot` turns a
    /// reset into QEMU exiting.
    StaysUpAfter(&'static str, u64),
    /// Exits on its own: the watchdog reset it.
    Resets,
}

/// Every case uses a 4 s hardware timeout: short, so a reset that should not
/// happen happens inside the test, and one that should does not take long.
const WATCHDOG_CASES: &[WatchdogCase] = &[
    WatchdogCase {
        name: "fed",
        config: "timeout-sec = \"4s\"\nboot-unit = \"confirm\"\nboot-sec = \"1min\"\n",
        cmdline: "",
        confirm: "/bin/true",
        // Three timeouts and more of being fed, then a halt.
        end: ("USR1", 14),
        expected: &[
            (
                "oxinit: watchdog: /dev/watchdog0, 4 s timeout; the boot has 60 s to reach confirm",
                "the configuration was read from /etc",
            ),
            (
                "looking again as it may yet appear",
                "a device whose driver is a module is waited for, not given up on",
            ),
            (
                "oxinit: watchdog: feeding /dev/watchdog0, 4 s timeout",
                "the device opened once its driver loaded, with the timeout asked for",
            ),
            (
                "oxinit: watchdog: the boot is confirmed",
                "a oneshot that ran to a clean exit confirms the boot",
            ),
            (
                "oxinit: watchdog: stopped",
                "a halt disarms the watchdog with the magic close",
            ),
            (
                "oxinit: halt",
                "the halt itself, after fourteen fed seconds",
            ),
        ],
        forbidden: &["did not reach", "panicked", "Kernel panic"],
        outcome: Outcome::StaysUpAfter("oxinit: halt", 12),
    },
    WatchdogCase {
        name: "overdue",
        config: "timeout-sec = \"4s\"\nboot-unit = \"confirm\"\nboot-sec = \"5min\"\n",
        cmdline: "oxinit.watchdog.boot-sec=8s",
        confirm: "/bin/false",
        end: ("TERM", 60),
        expected: &[
            (
                "the boot has 8 s to reach confirm",
                "the kernel command line overrode the file's boot-sec",
            ),
            (
                "oxinit: watchdog: feeding /dev/watchdog0, 4 s timeout",
                "the device was fed while the deadline ran",
            ),
            (
                "oxinit: watchdog: the boot did not reach confirm within 8 s",
                "a boot unit that failed never confirms the boot",
            ),
        ],
        forbidden: &[
            "the boot is confirmed",
            "oxinit: syncing",
            "oxinit: power off",
            "panicked",
            "Kernel panic",
        ],
        outcome: Outcome::Resets,
    },
];

/// Boot oxinit with a hardware watchdog under QEMU, twice: once fed until a
/// halt that has to disarm it, once with a boot that never confirms itself
/// and has to be reset.
///
/// x86_64 only. The watchdog is QEMU's i6300esb, a PC chipset device; the
/// aarch64 `virt` board has no watchdog the kernel drives this way.
fn test_watchdog(args: &[String]) -> Result<(), String> {
    let arch = find_arch(args)?;
    if arch.name != "x86_64" {
        return Err("test-watchdog is x86_64 only: its watchdog is QEMU's i6300esb".to_owned());
    }
    let engine = flag(args, "--engine")?.unwrap_or("docker").to_owned();
    let shell = find_shell(arch, args)?
        .ok_or("test-watchdog needs busybox: run `cargo xtask fetch` or pass --shell PATH")?;

    let (kernel, module) = watchdog_kernel(&engine)?;
    let binary = build(arch)?;

    let mut failures = Vec::new();
    for case in WATCHDOG_CASES {
        println!("\nxtask: === watchdog: {} ===", case.name);
        if let Err(e) = watchdog_case(arch, case, &kernel, &module, &binary, &shell) {
            failures.push(format!("{}: {e}", case.name));
        }
    }

    if failures.is_empty() {
        println!("\nxtask: the watchdog was fed, released, and starved as configured");
        return Ok(());
    }
    Err(failures.join("\n"))
}

fn watchdog_case(
    arch: Arch,
    case: &WatchdogCase,
    kernel: &Path,
    module: &Path,
    binary: &Path,
    shell: &Path,
) -> Result<(), String> {
    // No unit directory of its own: every unit is written below, because
    // these four are the whole of what the case is about.
    let staging = stage_units(arch, binary, Some(shell), false, "watchdog")?;

    let link = staging.join("bin/insmod");
    let _ = fs::remove_file(&link);
    #[cfg(unix)]
    std::os::unix::fs::symlink("busybox", &link)
        .map_err(|e| format!("symlink {}: {e}", link.display()))?;
    fs::copy(module, staging.join("i6300esb.ko")).map_err(|e| format!("copy module: {e}"))?;

    let etc = staging.join("etc/oxinit");
    let units = etc.join("units");
    fs::create_dir_all(&units).map_err(|e| format!("create {}: {e}", units.display()))?;
    fs::write(etc.join("watchdog.toml"), case.config)
        .map_err(|e| format!("write watchdog.toml: {e}"))?;

    let (signal, after) = case.end;
    let files = [
        (
            "default.toml",
            "[unit]\nwants = [\"load-watchdog\", \"confirm\", \"end\"]\n\n[target]\n".to_owned(),
        ),
        // Loaded by a unit rather than present at boot, which is what a
        // module from a distribution's udev looks like to oxinit: a device
        // that turns up a few seconds in.
        (
            "load-watchdog.toml",
            "[service]\ntype = \"oneshot\"\nexec = \"/bin/insmod /i6300esb.ko\"\n".to_owned(),
        ),
        (
            "confirm.toml",
            format!(
                "[unit]\nafter = [\"load-watchdog\"]\n\n\
                 [service]\ntype = \"oneshot\"\nexec = \"{}\"\n",
                case.confirm
            ),
        ),
        (
            "end.toml",
            format!(
                "[unit]\nafter = [\"confirm\"]\n\n\
                 [service]\nexec = '/bin/sh -c \"/bin/sleep {after}; /bin/kill -{signal} 1\"'\n"
            ),
        ),
    ];
    for (name, text) in files {
        fs::write(units.join(name), text).map_err(|e| format!("write {name}: {e}"))?;
    }

    let image = root().join(format!("target/oxinit-watchdog-{}.cpio.gz", case.name));
    let script = format!(
        "cd {} && find . | cpio --quiet -o -H newc | gzip -9 > {}",
        shell_quote(&staging),
        shell_quote(&image),
    );
    run(Command::new("sh").arg("-c").arg(script))?;

    let log = root().join(format!("target/test-watchdog-{}.log", case.name));
    let _ = fs::remove_file(&log);

    // `-no-reboot` turns the watchdog's reset into QEMU exiting, which is
    // what makes a reset observable at all.
    let mut child = Command::new(arch.qemu)
        .args(arch.machine)
        .args([
            "-kernel".as_ref(),
            kernel.as_os_str(),
            "-initrd".as_ref(),
            image.as_os_str(),
            "-device".as_ref(),
            "i6300esb".as_ref(),
            "-no-reboot".as_ref(),
            "-display".as_ref(),
            "none".as_ref(),
            "-serial".as_ref(),
            format!("file:{}", log.display()).as_ref(),
            "-append".as_ref(),
            format!("console={} {}", arch.console, case.cmdline).as_ref(),
            "-m".as_ref(),
            "512".as_ref(),
        ])
        .spawn()
        .map_err(|e| format!("run {}: {e}", arch.qemu))?;

    let read_log = || fs::read_to_string(&log).unwrap_or_default();
    let mut failures = Vec::new();

    match case.outcome {
        Outcome::Resets => {
            if !wait_for(&mut child, arch.timeout)? {
                failures.push(format!(
                    "qemu was still running after {}s: nothing reset it",
                    arch.timeout
                ));
            }
        }
        Outcome::StaysUpAfter(line, seconds) => {
            let mut seen = false;
            for _ in 0..arch.timeout * 10 {
                if read_log().contains(line) {
                    seen = true;
                    break;
                }
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }

            if seen {
                std::thread::sleep(std::time::Duration::from_secs(seconds));
                match child.try_wait() {
                    Ok(None) => println!("  ok    still up {seconds}s after `{line}`"),
                    _ => failures.push(format!(
                        "qemu exited within {seconds}s of `{line}`: the watchdog was still armed"
                    )),
                }
            } else {
                failures.push(format!("`{line}` never appeared, or qemu exited first"));
            }

            let _ = child.kill();
            let _ = child.wait();
        }
    }

    check(&read_log(), case.expected, case.forbidden, &[], failures)
}

/// What a container log must contain, and what each line proves.
///
/// The first three are M6 and nothing else tests them. The middle four are the
/// same features `test-boot` asserts on under QEMU, checked again here because
/// "it works when the kernel booted it" and "it works when a runtime execed
/// it" are different claims.
const EXPECTED_CONTAINER: &[(&str, &str)] = &[
    (
        "oxinit: pid 1 of a container",
        "M6: the runtime was detected",
    ),
    (
        "oxinit-m1: banner on",
        "M6: the runtime's stdio was kept — this log exists at all",
    ),
    (
        "already mounted, left alone: /proc",
        "M6: the runtime's mounts are tolerated, not reported as failures",
    ),
    ("oxinit: reached target default", "the graph resolved"),
    ("is ready", "sd_notify readiness"),
    ("uid=65534(nobody)", "the privilege drop"),
    ("got \"echo: hello\"", "socket activation"),
    (
        "oxinit: shutting down to power off",
        "M6: the runtime's stop signal is an ordered shutdown",
    ),
    (
        "power off: exiting with status 0",
        "M6: exiting, rather than a reboot(2) that is not oxinit's to do",
    ),
    (
        "oxinit: logs: shipper connected",
        "M7: oxlogd took the log socket",
    ),
];

/// Additionally, when the container has the capabilities and a writable
/// cgroupfs. Unprivileged is the default because it is what `docker run` gives
/// everyone, and oxinit is supposed to degrade rather than refuse.
const EXPECTED_PRIVILEGED: &[(&str, &str)] = &[
    (
        "oxinit: pid 1 is in",
        "M5: init.scope, in a container's own cgroup namespace",
    ),
    ("limited: memory", "M3: the [resources] limits landed"),
];

/// "can't access tty" is absent from [`FORBIDDEN`]'s container counterpart on
/// purpose: a detached container has no terminal for `tty = true` to claim,
/// and busybox saying so is correct there.
const FORBIDDEN_CONTAINER: &[&str] = &["panicked"];

const CONTAINER_IMAGE: &str = "oxinit:test";
const CONTAINER_NAME: &str = "oxinit-container-test";

/// The line that means the boot finished and it is fair to ask for a stop.
const BOOTED: &str = "oxinit: reached target default";

/// How long to wait for that line.
const BOOT_TIMEOUT: u32 = 30;

/// How long the runtime waits after `SIGTERM` before `SIGKILL`.
///
/// Deliberately longer than the default ten seconds. A test that failed
/// because the grace period was tight would be testing the grace period; the
/// assertion that matters is the exit code, and a `SIGKILL` shows up there as
/// 137 no matter how long the wait was.
const STOP_GRACE: u32 = 30;

/// The image the README tells a newcomer to run.
///
/// Same build path as `container`, from `demo/` instead of `units/`, and it
/// runs in the foreground so that what a reader sees here is exactly what the
/// README says they will see.
fn demo(args: &[String]) -> Result<(), String> {
    let engine = flag(args, "--engine")?.unwrap_or("docker").to_owned();
    let arch = find_arch(args)?;
    let tag = flag(args, "--tag")?.unwrap_or(DEMO_IMAGE).to_owned();

    let shell = find_shell(arch, args)?;
    if shell.is_none() {
        return Err(format!(
            "the demo needs a shell in the image. Run `cargo xtask fetch --arch {}` first.",
            arch.name
        ));
    }

    let binary = build(arch)?;
    let staging = stage_units(arch, &binary, shell.as_deref(), false, "demo")?;
    let dockerfile = write_dockerfile()?;

    println!("xtask: building {tag}");
    run(Command::new(&engine).args([
        "build".as_ref(),
        "-q".as_ref(),
        "-t".as_ref(),
        tag.as_ref(),
        "-f".as_ref(),
        dockerfile.as_os_str(),
        staging.as_os_str(),
    ]))?;

    if args.iter().any(|arg| arg == "--build-only") {
        println!("xtask: built {tag}");
        return Ok(());
    }

    remove_named(&engine, DEMO_NAME);

    println!("xtask: running it. Ctrl-C, or `{engine} stop {DEMO_NAME}`, ends it.\n");
    run(Command::new(&engine).args(["run", "--rm", "--name", DEMO_NAME, "-p", "8080:8080", &tag]))
}

/// Every command the README's opening section tells a newcomer to run, and
/// what each one has to produce.
///
/// The demo is the first thing anybody sees, so it is the worst thing to let
/// rot — and this project has already learned once, in M13, that an artifact
/// nothing runs stops being true quietly. A README that tells someone to type
/// something that no longer works is worse than a README with nothing in it.
fn test_demo(args: &[String]) -> Result<(), String> {
    let engine = flag(args, "--engine")?.unwrap_or("docker").to_owned();
    let mut build = args.to_vec();
    build.push("--build-only".to_owned());
    demo(&build)?;

    remove_named(&engine, DEMO_NAME);
    run(Command::new(&engine)
        .args([
            "run",
            "-d",
            "--name",
            DEMO_NAME,
            "-p",
            "8080:8080",
            DEMO_IMAGE,
        ])
        .stdout(Stdio::null()))?;

    let result = drive_demo(&engine);
    remove_named(&engine, DEMO_NAME);
    result
}

fn drive_demo(engine: &str) -> Result<(), String> {
    let mut failures = Vec::new();

    println!("xtask: waiting for the demo to finish booting");
    if !wait_for_line_in(engine, DEMO_NAME, "oxinit: reached target default", 30)? {
        return Err("the demo never reached its default target".to_owned());
    }

    // `docker exec oxinit-demo /bin/oxctl list`
    let list = exec_in(engine, DEMO_NAME, &["/bin/oxctl", "list"])?;
    for unit in ["clock", "counter", "logs", "webhook-socket"] {
        if !list.contains(unit) {
            failures.push(format!("`oxctl list` does not mention `{unit}`"));
        }
    }

    // `docker exec oxinit-demo /bin/oxctl logs counter`
    let logs = exec_in(engine, DEMO_NAME, &["/bin/oxctl", "logs", "counter"])?;
    if !logs.contains("tick ") {
        failures.push("`oxctl logs counter` shows no ticks".to_owned());
    }

    // `curl localhost:8080` — the socket-activated service, which was not
    // running until this line.
    let before = exec_in(engine, DEMO_NAME, &["/bin/oxctl", "status", "webhook"])?;
    if !before.contains("inactive") {
        failures.push("`webhook` was already running before anything connected".to_owned());
    }

    let answer = capture("curl", &["-s", "--max-time", "10", "http://localhost:8080"])?;
    if !answer.contains("oxinit started this service because you connected") {
        failures.push(format!("curl localhost:8080 said {answer:?}"));
    }

    // `docker stop` — the whole point, and the thing most images fail.
    println!("xtask: stopping it the way the README says to");
    let started = std::time::Instant::now();
    run(Command::new(engine)
        .args(["stop", "-t", "30", DEMO_NAME])
        .stdout(Stdio::null()))?;
    let took = started.elapsed();

    let status = inspect_named(engine, DEMO_NAME, "{{.State.ExitCode}}")?;
    println!(
        "xtask: stopped in {:.1}s, exit code {status}",
        took.as_secs_f32()
    );
    if status != "0" {
        failures.push(format!(
            "exit code {status}, not 0 — the README promises a clean stop"
        ));
    }

    if failures.is_empty() {
        println!("xtask: every command the README gives a newcomer works");
        return Ok(());
    }

    Err(format!(
        "{} README claim(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    ))
}

/// The published demo image, and the container it runs as.
const DEMO_IMAGE: &str = "oxinit:demo";
const DEMO_NAME: &str = "oxinit-demo";

/// `test-boot` for a runtime that is not QEMU.
///
/// Builds the same root filesystem the initramfs is packed from, as a
/// container image; runs it; waits for the boot to finish; asks the runtime to
/// stop it the way an operator would; and asserts on the log and on the exit
/// code. The exit code is the point: before M6 every `docker stop` ended in
/// `SIGKILL` and 137, because `SIGTERM` did nothing and PID 1 never exited.
fn container(args: &[String]) -> Result<(), String> {
    let engine = flag(args, "--engine")?.unwrap_or("docker").to_owned();
    let privileged = args.iter().any(|arg| arg == "--privileged");

    let arch = find_arch(args)?;
    let shell = find_shell(arch, args)?;
    let binary = build(arch)?;

    // `false`, unlike `test-boot`: no unit that ends the test by signalling
    // PID 1, because what ends this one is the runtime's stop — which is the
    // thing being tested.
    let staging = stage_units(arch, &binary, shell.as_deref(), false, "units")?;
    let dockerfile = write_dockerfile()?;

    println!("xtask: building {CONTAINER_IMAGE} with {engine}");
    run(Command::new(&engine).args([
        "build".as_ref(),
        "-q".as_ref(),
        "-t".as_ref(),
        CONTAINER_IMAGE.as_ref(),
        "-f".as_ref(),
        dockerfile.as_os_str(),
        staging.as_os_str(),
    ]))?;

    // Left over from a run that was interrupted before it could clean up.
    remove(&engine);

    let mut start = vec!["run", "-d", "--name", CONTAINER_NAME];
    if privileged {
        start.push("--privileged");
    }
    start.push(CONTAINER_IMAGE);

    run(Command::new(&engine).args(&start).stdout(Stdio::null()))?;

    let result = drive(&engine, privileged);
    remove(&engine);
    result
}

/// Wait for the boot, stop it, and check what came out.
///
/// Split from [`container`] so that the container is removed on every path out
/// of it, including a failed assertion.
fn drive(engine: &str, privileged: bool) -> Result<(), String> {
    println!("xtask: waiting up to {BOOT_TIMEOUT}s for `{BOOTED}`");
    let booted = wait_for_line(engine, BOOTED, BOOT_TIMEOUT)?;

    let mut failures = Vec::new();
    if !booted {
        failures.push(format!("the container never logged `{BOOTED}`"));
    }

    // The claim M7 rests on: oxinit holds the read end of every pipe, so a
    // restarted oxlogd is handed them all again and a service writing into one
    // never notices. Killing the shipper and watching a live file keep growing
    // is the only way to tell that from a design that merely looks right.
    failures.extend(survives_a_shipper_restart(engine)?);

    println!("xtask: asking {engine} to stop it");
    let started = std::time::Instant::now();
    run(Command::new(engine)
        .args(["stop", "-t", &STOP_GRACE.to_string(), CONTAINER_NAME])
        .stdout(Stdio::null()))?;
    let took = started.elapsed();

    let status = inspect(engine, "{{.State.ExitCode}}")?;
    println!(
        "xtask: stopped in {:.1}s, exit code {status}",
        took.as_secs_f32()
    );

    if status != "0" {
        failures.push(format!(
            "exit code {status}, not 0. 137 is SIGKILL — the runtime gave up \
             waiting, which is what M6 exists to fix"
        ));
    }

    let mut expected = EXPECTED_CONTAINER.to_vec();
    if privileged {
        expected.extend_from_slice(EXPECTED_PRIVILEGED);
    }

    // No sequence. `docker logs` hands back stdout and stderr as separate
    // streams, so concatenating them destroys the interleaving — and
    // asserting an order the harness cannot observe would be asserting
    // nothing. The two QEMU suites read one serial port and can.
    check(
        &logs(engine)?,
        &expected,
        FORBIDDEN_CONTAINER,
        &[],
        failures,
    )
}

/// Restart `oxlogd` under a running `ticker` and check the log keeps growing.
///
/// Returns what went wrong, if anything, rather than failing early: a
/// container that is still up has more to say, and the caller reports it all
/// at once.
fn survives_a_shipper_restart(engine: &str) -> Result<Vec<String>, String> {
    const TICKER: &str = "/var/log/oxinit/ticker.log";

    let count = |engine: &str| -> Result<usize, String> {
        let out = exec(
            engine,
            &["/bin/sh", "-c", &format!("/bin/wc -l < {TICKER}")],
        )?;
        out.trim()
            .parse()
            .map_err(|_| format!("`wc -l < {TICKER}` said `{}`", out.trim()))
    };

    let before = count(engine)?;
    if before == 0 {
        return Ok(vec![format!(
            "{TICKER} was empty before the restart, so the rest proves nothing"
        )]);
    }

    println!("xtask: restarting oxlogd under a running ticker ({before} lines so far)");
    exec(engine, &["/bin/oxctl", "restart", "oxlogd"])?;

    // Long enough for the stop, the restart backoff, the reconnect, and a few
    // more ticks. Nothing here is instantaneous and none of it is worth a
    // polling loop.
    std::thread::sleep(std::time::Duration::from_secs(5));

    let after = count(engine)?;
    println!("xtask: {after} lines after it came back");

    if after <= before {
        return Ok(vec![format!(
            "{TICKER} stopped at {before} lines across an oxlogd restart; \
             the descriptor was not handed to the replacement"
        )]);
    }

    Ok(Vec::new())
}

/// Run something inside the container and return its standard output.
fn exec(engine: &str, argv: &[&str]) -> Result<String, String> {
    exec_in(engine, CONTAINER_NAME, argv)
}

fn exec_in(engine: &str, name: &str, argv: &[&str]) -> Result<String, String> {
    let mut command = Command::new(engine);
    command.args(["exec", name]).args(argv);

    let out = command
        .output()
        .map_err(|e| format!("run {engine} exec: {e}"))?;

    if !out.status.success() {
        return Err(format!(
            "{engine} exec {}: {}",
            argv.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Poll the log until `needle` shows up. `false` on timeout.
fn wait_for_line(engine: &str, needle: &str, seconds: u32) -> Result<bool, String> {
    wait_for_line_in(engine, CONTAINER_NAME, needle, seconds)
}

fn wait_for_line_in(engine: &str, name: &str, needle: &str, seconds: u32) -> Result<bool, String> {
    for _ in 0..seconds * 5 {
        if logs_of(engine, name)?.contains(needle) {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(false)
}

/// Everything the container has written, both streams.
///
/// oxinit reports failures on stderr and everything else on stdout, and the
/// assertions do not care which — so they are concatenated rather than kept
/// apart.
fn logs(engine: &str) -> Result<String, String> {
    logs_of(engine, CONTAINER_NAME)
}

fn logs_of(engine: &str, name: &str) -> Result<String, String> {
    let out = Command::new(engine)
        .args(["logs", name])
        .output()
        .map_err(|e| format!("run {engine} logs: {e}"))?;

    Ok(String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

fn inspect(engine: &str, format: &str) -> Result<String, String> {
    inspect_named(engine, CONTAINER_NAME, format)
}

fn inspect_named(engine: &str, name: &str, format: &str) -> Result<String, String> {
    let out = Command::new(engine)
        .args(["inspect", "-f", format, name])
        .output()
        .map_err(|e| format!("run {engine} inspect: {e}"))?;

    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Best-effort, and called on every path out of a run.
fn remove(engine: &str) {
    remove_named(engine, CONTAINER_NAME);
}

fn remove_named(engine: &str, name: &str) {
    let _ = Command::new(engine)
        .args(["rm", "-f", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The image is the staged tree and an entrypoint, and nothing else.
///
/// `FROM scratch` because there is nothing to layer on: oxinit is statically
/// linked, and everything it needs — the shell, the client, the units, the
/// user database — is already in the tree. A base image would only add things
/// that could hide a missing one.
///
/// Written outside the build context so it does not end up inside the image it
/// describes.
fn write_dockerfile() -> Result<PathBuf, String> {
    const DOCKERFILE: &str = "\
# Written by `cargo xtask container`. The build context is the same staged
# tree `cargo xtask boot` packs into a cpio.
FROM scratch
COPY . /
ENTRYPOINT [\"/init\"]
";

    let path = root().join("target/oxinit.dockerfile");
    fs::write(&path, DOCKERFILE).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(path)
}

/// Pack the staged tree into a cpio initramfs.
fn pack_initramfs(
    arch: Arch,
    binary: &Path,
    shell: Option<&Path>,
    test: bool,
) -> Result<PathBuf, String> {
    let staging = stage(arch, binary, shell, test)?;
    let image = root().join(format!("target/oxinit-{}.cpio.gz", arch.name));

    // bsdcpio and GNU cpio both accept `-o -H newc`, which is the format the
    // kernel's initramfs unpacker reads.
    let script = format!(
        "cd {} && find . | cpio --quiet -o -H newc | gzip -9 > {}",
        shell_quote(&staging),
        shell_quote(&image),
    );
    run(Command::new("sh").arg("-c").arg(script))?;

    Ok(image)
}

/// Assemble the root filesystem: the binary as `/init`, optionally with a
/// shell at `/bin/sh`, plus the client, the test fixtures, a user database,
/// and the units.
///
/// One tree, two destinations. The kernel unpacks an initramfs and runs
/// `/init`, and a container runtime execs the image's entrypoint — which is
/// the same binary in the same place — so `boot` and `container` are the same
/// filesystem packed two ways. That is deliberate: a container test that ran a
/// different image from the QEMU test would not be testing the same thing.
///
/// The kernel needs nothing but `/init`, but M0 supervises a shell, and an
/// image containing only `/init` has no shell to spawn — you get a booting
/// init with no prompt and a spawn error in the log. So `--shell PATH` (or
/// `$OXINIT_SHELL`) adds a statically linked shell, normally busybox, at
/// `/bin/sh`. Without it the boot still proves the mount, console, signalfd,
/// and reap paths, which is most of M0.
fn stage(arch: Arch, binary: &Path, shell: Option<&Path>, test: bool) -> Result<PathBuf, String> {
    stage_units(arch, binary, shell, test, "units")
}

/// As [`stage`], but from a named unit directory.
///
/// `units/` is the test suite: it holds services that fail on purpose, hang on
/// purpose and refuse to stop, because that is what a test image is for.
/// `demo/` is the small clean set the published image runs — none of that
/// belongs in the first thing somebody sees.
fn stage_units(
    arch: Arch,
    binary: &Path,
    shell: Option<&Path>,
    test: bool,
    units: &str,
) -> Result<PathBuf, String> {
    let staging = root().join(format!("target/initramfs-{}-{units}", arch.name));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| format!("create {}: {e}", staging.display()))?;

    install(binary, &staging.join("init"))?;

    // Unconditionally, because the client and the fixtures below go here too.
    // Created only alongside a shell, an image built without one failed on the
    // first thing that tried to land in it.
    let bin = staging.join("bin");
    fs::create_dir_all(&bin).map_err(|e| format!("create {}: {e}", bin.display()))?;

    match shell {
        Some(path) => {
            install(path, &bin.join("sh"))?;

            if is_busybox(path) {
                install_applets(path, &staging)?;
            }
        }
        None => println!(
            "xtask: no shell in the image; oxinit will log a spawn failure for /bin/sh. \
             Pass --shell PATH (busybox, statically linked) for a prompt."
        ),
    }

    // The client and the log writer. Part of the system, unlike the fixtures
    // below.
    for program in ["oxctl", "oxlogd"] {
        let binary = build_package(arch, program)?;
        install(&binary, &staging.join("bin").join(program))?;
    }

    // Test fixtures. Only useful in a test image, and only there because
    // nothing in busybox sends a unix datagram or speaks LISTEN_FDS.
    for fixture in ["notify-probe", "listen-probe"] {
        if let Ok(binary) = build_package(arch, fixture) {
            install(&binary, &staging.join("bin").join(fixture))?;
        }
    }

    install_passwd(&staging)?;

    // Units, if any. `/etc` rather than `/usr/lib`, since a hand-assembled
    // test image is the operator's, not a package's.
    let units_src = root().join(units);
    if units_src.is_dir() {
        let units_dst = staging.join("etc/oxinit/units");
        fs::create_dir_all(&units_dst)
            .map_err(|e| format!("create {}: {e}", units_dst.display()))?;

        let mut count = 0;
        for entry in
            fs::read_dir(&units_src).map_err(|e| format!("read {}: {e}", units_src.display()))?
        {
            let path = entry.map_err(|e| format!("read entry: {e}"))?.path();
            if path.extension().is_some_and(|ext| ext == "toml") {
                if let Some(name) = path.file_name() {
                    fs::copy(&path, units_dst.join(name))
                        .map_err(|e| format!("copy {}: {e}", path.display()))?;
                    count += 1;
                }
            }
        }
        println!("xtask: installed {count} units from {units}/");

        // A user manager's units, from `<units>/user/`, where the user
        // manager in the same set looks for them.
        let user_src = units_src.join("user");
        if user_src.is_dir() {
            let user_dst = staging.join("etc/oxinit/user-units");
            fs::create_dir_all(&user_dst)
                .map_err(|e| format!("create {}: {e}", user_dst.display()))?;
            let mut count = 0;
            for entry in
                fs::read_dir(&user_src).map_err(|e| format!("read {}: {e}", user_src.display()))?
            {
                let path = entry.map_err(|e| format!("read entry: {e}"))?.path();
                if path.extension().is_some_and(|ext| ext == "toml") {
                    if let Some(name) = path.file_name() {
                        fs::copy(&path, user_dst.join(name))
                            .map_err(|e| format!("copy {}: {e}", path.display()))?;
                        count += 1;
                    }
                }
            }
            println!("xtask: installed {count} user units from {units}/user/");
        }

        if test {
            install_test_shutdown(&units_dst)?;
        }
    }

    Ok(staging)
}

/// Applets worth having in a debug shell. busybox is a multi-call binary: it
/// picks its behaviour from argv[0], so without these names `ls` and `cat` do
/// not exist and the shell can only run its own builtins.
const APPLETS: &[&str] = &[
    "cat", "ls", "ps", "sleep", "mount", "umount", "hostname", "grep", "poweroff", "reboot",
    "dmesg", "kill", "mkdir", "echo", "true", "false", "date", "id", "sed", "wc", "chown", "chmod",
];

/// Whether to treat this binary as busybox, by filename.
///
/// A heuristic, and deliberately a shallow one: the alternative is executing
/// the binary to ask, which does not work when the host is not Linux — which
/// is the case this whole cross-compiling setup exists for.
fn is_busybox(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains("busybox"))
}

/// How long the test image runs *after boot finishes* before asking oxinit to
/// shut down.
///
/// Long enough for the slowest thing being asserted on: the watchdog miss at
/// three seconds, its stop timeout, the escalation to `cgroup.kill` after
/// that, and a timer that has to fire more than once.
///
/// Measured from the default target rather than from the start of boot, and
/// that distinction is the whole of it. Counting from boot made the budget the
/// sum of two unrelated things — how long the machine takes to come up, which
/// varies with the image and the host, and how long the assertions need, which
/// does not. M11 then made boot wait for each unit to finish activating rather
/// than merely to be issued, and M13 and M14 added units to wait for; the
/// number here had not moved since M5. It went over on a loaded CI runner
/// against the distribution image, where the boot is slowest, and the unit
/// whose assertion lost the race was the last one in the queue.
const TEST_UPTIME: u32 = 16;

/// The unit that makes `test-boot` end.
///
/// Only ever written into a test image. `cargo xtask boot` gives you a machine
/// that stays up, which is the whole point of it.
fn install_test_shutdown(units: &Path) -> Result<(), String> {
    // `after = ["default"]` is what anchors the clock to the end of boot. The
    // target is reached when everything ordered before it has finished
    // activating, so the sleep below covers only what the assertions need and
    // none of what the image takes to come up.
    let unit = format!(
        "# Written by `cargo xtask test-boot`. Not in units/.\n\
         [unit]\n\
         description = \"End the test\"\n\
         after       = [\"default\"]\n\n\
         [service]\n\
         exec = '/bin/sh -c \"/bin/sleep {TEST_UPTIME}; /bin/kill -TERM 1\"'\n"
    );

    fs::write(units.join("test-shutdown.toml"), unit)
        .map_err(|e| format!("write test-shutdown.toml: {e}"))?;

    // Unreachable units do not start, so it has to be pulled into `default`.
    // Edited rather than duplicated: a second copy of the unit set would drift
    // from the real one and the test would stop testing it.
    let default = units.join("default.toml");
    let text =
        fs::read_to_string(&default).map_err(|e| format!("read {}: {e}", default.display()))?;

    const MARKER: &str = "wants       = [";
    if !text.contains(MARKER) {
        return Err(format!(
            "{} no longer contains `{MARKER}`, so test-shutdown cannot be pulled in",
            default.display()
        ));
    }

    let patched = text.replacen(MARKER, &format!("{MARKER}\n    \"test-shutdown\","), 1);
    fs::write(&default, patched).map_err(|e| format!("write {}: {e}", default.display()))?;

    Ok(())
}

/// A user database, so a unit can declare `user` and mean something.
///
/// A cpio initramfs has no `/etc` unless something puts one there, and
/// `nobody` is the account the test units drop to. `nobody` is a member of
/// `oxinit` as well as its own primary group, which is what makes the
/// supplementary-group half of the privilege drop visible in `id` output.
fn install_passwd(staging: &Path) -> Result<(), String> {
    const PASSWD: &str = "\
root:x:0:0:root:/root:/bin/sh
nobody:x:65534:65534:nobody:/:/bin/false
";

    const GROUP: &str = "\
root:x:0:
oxinit:x:900:nobody
nogroup:x:65534:
";

    let etc = staging.join("etc");
    fs::create_dir_all(&etc).map_err(|e| format!("create {}: {e}", etc.display()))?;

    fs::write(etc.join("passwd"), PASSWD).map_err(|e| format!("write passwd: {e}"))?;
    fs::write(etc.join("group"), GROUP).map_err(|e| format!("write group: {e}"))?;

    Ok(())
}

/// Applets a real distribution puts in `/usr/bin` rather than `/bin`.
///
/// A unit names an absolute path, so where an applet lives is part of what the
/// unit says. The hand-assembled image follows Alpine here rather than the
/// other way round, so one unit set works on both.
const USR_BIN_APPLETS: &[&str] = &["id"];

/// Install busybox under its own name plus a symlink per applet.
fn install_applets(shell: &Path, root: &Path) -> Result<(), String> {
    let bin = root.join("bin");
    let busybox = bin.join("busybox");
    install(shell, &busybox)?;

    let usr_bin = root.join("usr/bin");
    fs::create_dir_all(&usr_bin).map_err(|e| format!("create {}: {e}", usr_bin.display()))?;

    for applet in APPLETS {
        let (dir, target) = if USR_BIN_APPLETS.contains(applet) {
            (&usr_bin, "../../bin/busybox")
        } else {
            (&bin, "busybox")
        };

        let link = dir.join(applet);
        let _ = fs::remove_file(&link);

        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link)
            .map_err(|e| format!("symlink {}: {e}", link.display()))?;
    }

    println!("xtask: installed busybox with {} applets", APPLETS.len());
    Ok(())
}

/// Copy a file into the staging tree and make it executable.
fn install(from: &Path, to: &Path) -> Result<(), String> {
    fs::copy(from, to).map_err(|e| format!("copy {} to {}: {e}", from.display(), to.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(to, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod {}: {e}", to.display()))?;
    }

    Ok(())
}

/// The shell to place at `/bin/sh`, if any. Optional by design — see
/// [`pack_initramfs`].
fn find_shell(arch: Arch, args: &[String]) -> Result<Option<PathBuf>, String> {
    // Arch-suffixed first. A shell is a binary for one architecture, and
    // silently packing an x86_64 busybox into an aarch64 image produces a boot
    // where every unit fails to exec and nothing says why.
    let path = match flag(args, "--shell")? {
        Some(path) => PathBuf::from(path),
        None => match per_arch(arch, "OXINIT_SHELL") {
            Some(path) => path,
            // Same fallback as the kernel, and for the same reason: two
            // architectures in one tree means two files, named after which.
            None => match in_tree(format!("target/busybox-{}", arch.name)) {
                Some(path) => path,
                None => return Ok(None),
            },
        },
    };

    if !path.exists() {
        return Err(format!("no shell at {}", path.display()));
    }
    Ok(Some(path))
}

/// A path under the workspace root, if something is actually there.
fn in_tree(relative: String) -> Option<PathBuf> {
    let path = root().join(relative);
    path.exists().then_some(path)
}

/// `$OXINIT_<NAME>_<ARCH>`, then `$OXINIT_<NAME>`.
///
/// The suffixed form is what makes two architectures usable from one shell
/// session; the bare one is what a single-architecture setup already has.
fn per_arch(arch: Arch, name: &str) -> Option<PathBuf> {
    let suffixed = format!("{name}_{}", arch.name.to_uppercase());

    env::var(&suffixed)
        .or_else(|_| env::var(name))
        .ok()
        .map(PathBuf::from)
}

fn find_kernel(arch: Arch, args: &[String]) -> Result<PathBuf, String> {
    if let Some(path) = flag(args, "--kernel")? {
        return Ok(PathBuf::from(path));
    }

    if let Some(path) = per_arch(arch, "OXINIT_KERNEL") {
        return Ok(path);
    }

    // A kernel is for one architecture too, so the fallback in the tree is
    // named after it rather than being one file two arches fight over.
    if let Some(path) = in_tree(format!("target/vmlinuz-{}", arch.name)) {
        return Ok(path);
    }
    let default = root().join(format!("target/vmlinuz-{}", arch.name));

    Err(format!(
        "no {} kernel image. Pass --kernel PATH, set $OXINIT_KERNEL_{} or \
         $OXINIT_KERNEL, or put one at {}.\nOn Linux the running kernel is \
         usually at /boot/vmlinuz-$(uname -r); Alpine publishes both \
         architectures under releases/<arch>/netboot/.",
        arch.name,
        arch.name.to_uppercase(),
        default.display()
    ))
}

/// Value of `--name VALUE`, if present.
fn flag<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>, String> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == name {
            return match it.next() {
                Some(value) => Ok(Some(value.as_str())),
                None => Err(format!("{name} needs a value")),
            };
        }
    }
    Ok(None)
}

fn run(command: &mut Command) -> Result<(), String> {
    let name = command.get_program().to_string_lossy().into_owned();

    let status = command
        .stdin(Stdio::inherit())
        .status()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{name} not found; is it installed?"),
            _ => format!("run {name}: {e}"),
        })?;

    if !status.success() {
        return Err(format!("{name} failed with {status}"));
    }
    Ok(())
}

fn cargo() -> String {
    env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

/// The workspace root, derived from this crate's manifest rather than the
/// current directory, so `cargo xtask` works from any subdirectory.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}
