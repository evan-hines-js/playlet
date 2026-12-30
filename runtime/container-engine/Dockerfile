# syntax=docker/dockerfile:1
ARG GATEWAY_IMAGE
FROM docker:27.5.1-dind@sha256:aa3df78ecf320f5fafdce71c659f1629e96e9de0968305fe1de670e0ca9176ce AS docker
FROM docker AS engine-root
RUN mkdir -p /sandbox /socket /run/playlet-engine/tmp /var/lib/docker /sys/fs/cgroup
FROM docker AS tools
RUN apk add --no-cache curl zstd
WORKDIR /tools
# releases: https://github.com/google/gvisor
RUN curl -fsSLo gvisor.tar.zstd https://storage.googleapis.com/gvisor/releases/release/20261130.0/x86_64/gvisor.tar.zstd && \
    echo '8550a08e09926743e0973073ee0b15d2af3fb32e749dbf4b892c7cd76bdd9d5f57c43faffb602bd8e663c5c4004505c1e11281790fbbbe3fa00b5f34e4604aaf  gvisor.tar.zstd' | sha512sum -c - && \
    zstd -d gvisor.tar.zstd -o gvisor.tar && tar xf gvisor.tar && \
    curl -fsSLo jq https://github.com/jqlang/jq/releases/download/jq-1.8.1/jq-linux-amd64 && \
    echo '020468de7539ce70ef1bceaf7cde2e8c4f2ca6c3afb84642aabc5c97d9fc2a0d  jq' | sha256sum -c - && chmod 755 jq
FROM ${GATEWAY_IMAGE}
# The gateway starts the Playlet driver from driver_dir = "/opt/playlet/driver". It
# launches each VM with the image's stock /usr/local/bin/openshell-driver-vm.
COPY --from=engine-inputs /openshell-driver-vm /opt/playlet/driver/openshell-driver-vm
COPY --from=engine-root / /opt/playlet/container-engine/rootfs/
# Optional operator-packaged tools that the job runner bind-mounts into job containers.
COPY --from=engine-inputs /job-tools/ /opt/playlet/container-engine/rootfs/usr/local/bin/
COPY --from=docker /usr/local/bin/docker /opt/playlet/container-engine/docker
COPY --from=tools /tools/jq /opt/playlet/container-engine/jq
COPY --from=tools /tools/runsc /opt/playlet/container-engine/runsc
COPY --from=tools /tools/gvisor-bin /opt/playlet/container-engine/gvisor-bin
COPY start-engine engine-config.json /opt/playlet/container-engine/
COPY --from=engine-inputs /images/ /opt/playlet/container-engine/images/
