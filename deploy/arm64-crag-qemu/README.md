# ARM64 Docker CRAG compatibility experiment

On an ARM64 host, the x86-64 CRAG process may be single-threaded from the guest's point of view while QEMU's RCU callback thread is still alive in the same host thread group. Linux then rejects the combined user and mount namespace transition. A separate address-layout issue can affect the bundled CLI after CRAG starts. The experiment uses the original CRAG package and limits the alternate QEMU to one local Docker slot.

## Source and build

- QEMU source is the 10.2.3 release from [qemu.org](https://download.qemu.org/qemu-10.2.3.tar.xz), SHA-256 2aa0e420e4ea89ea34a833f4c4eced96a35b51a9ee8568b232692729b60b064d.
- Apply qemu-10.2.3.patch from an unpacked source tree with patch -p1. It covers the RCU worker lifecycle and the guest base used by x86-64 linux-user on AArch64.
- The verified test build used ARM64 Debian bookworm and GCC 12.2.0. Configure with --target-list=x86_64-linux-user --static --disable-docs --disable-tools --disable-plugins --disable-download --disable-debug-info --disable-werror --disable-capstone --extra-cflags=-O1. Compile target/i386/tcg/translate.c with -O2. Build private-start.c with cc -O2 -static. Review the toolchain and outputs before adding a new approved digest.
- The draft hooks accept the exact tested artifact digests as a fail-closed check. Rebuilds with different compiler versions or build paths may have different digests. Release packaging and a reproducible build with published checksums are follow-up work.

## Scope, verification and rollback

The Rust control plane reads arm64-private-qemu/slot from KIN_PROJECT_ROOT/config. Write the single local slot ID in the selector. A deployment opting in needs the approved qemu-base and private-start files plus a seccomp.json derived from this release's crag-v2-seccomp.json with the single mount flags rule shown in the integration. Keep the directory controlled by the operator. Default deployments leave this directory absent. Node, KVM and host slots keep their current startup paths. The slot stays a non-root container with a read-only root filesystem. The launcher creates its own user and mount namespaces, checks the new binfmt table, and registers QEMU inside that scope. The host registration stays in service for ordinary launches and Docker exec.

The mount rule filters the numeric flags and cannot inspect the filesystem type passed through a pointer. This widens the selected container's syscall surface. The RCU worker stop and restart sequence also needs review for blocking callbacks, fork and signals. The guest base was tested on one ARM64 host. Use an isolated host for tests and leave the feature opt-in.

To roll back the opt-in, stop the slot, remove the selector and start it through the panel so Docker recreates the container with the standard profile. The original CRAG startup failure may recur on that host. A rollback or rebuild interrupts active requests.

Validation on ARM64 Ubuntu with QEMU 10.2.3 and CRAG 6.0.23 included two healthy starts through the panel, official login and one Haiku response. The synthetic QEMU regression passed 180 single-thread runs and retained the expected rejection for 20 multithread runs. Long-running streams, tool continuations, multiple slots and other kernel policies remain untested.

The Rust regression test checks the entrypoint, bind mounts, core dump limit and seccomp profile sent through the Docker Engine API. The gateway build can be checked with cargo check --locked -p gateway-bin --bin kin-gateway.
