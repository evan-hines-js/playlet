# syntax=docker/dockerfile:1
ARG GATEWAY_IMAGE
FROM docker:29.10.2-dind@sha256:2e5afaf0dca61bfd7da2939d4d446772b9fdcd2f9da0d18a4613d4a454dfb30c AS docker
FROM docker AS engine-root
RUN mkdir -p /sandbox /socket /run/playlet-engine/tmp /var/lib/docker /sys/fs/cgroup
FROM docker AS tools
RUN apk add --no-cache curl zstd
WORKDIR /tools
# releases: https://github.com/google/gvisor
RUN curl -fsSLo gvisor.tar.zstd https://storage.googleapis.com/gvisor/releases/release/20261231.0/x86_64/gvisor.tar.zstd && \
    echo 'ea2c99d0312d741d870e62ce0d4fdaf2de23b473a32056da5d4e40023ce3bc29abbb4295eafd3e1142f5c6ca83e98724870e890998160ec33ea0274fec526eb2  gvisor.tar.zstd' | sha512sum -c - && \
    zstd -d gvisor.tar.zstd -o gvisor.tar && tar xf gvisor.tar && \
    curl -fsSLo jq https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-amd64 && \
    echo 'b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f  jq' | sha256sum -c - && chmod 755 jq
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
