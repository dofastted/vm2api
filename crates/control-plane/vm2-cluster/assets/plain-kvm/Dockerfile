# Runtime of the plain KVM machines (机器 page): QEMU and what prepares a machine's disk.
# Built on the target host the first time it is needed (src/machines/kvm.rs), never published.
FROM debian:13-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      qemu-system-x86 qemu-utils xorriso curl ca-certificates socat \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin vm \
 && install -d -o vm -g vm /vm /images /run/vm
COPY plain-kvm /usr/local/bin/plain-kvm
ENTRYPOINT ["plain-kvm"]
