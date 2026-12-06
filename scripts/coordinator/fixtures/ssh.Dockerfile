ARG SWARM_RUNTIME_BASE=rust:1.99.0-trixie
FROM ${SWARM_RUNTIME_BASE}

# The runner starts sshd with a disposable host key and an isolated config.
RUN set -eu; \
    policy=/usr/sbin/policy-rc.d; \
    saved_policy="$(mktemp -d)"; \
    if [ -e "$policy" ] || [ -L "$policy" ]; then mv "$policy" "$saved_policy/original"; fi; \
    printf '#!/bin/sh\nexit 101\n' > "$policy"; \
    chmod 0755 "$policy"; \
    apt-get -o Acquire::Retries=1 -o Acquire::http::Timeout=20 -o APT::Update::Error-Mode=any update; \
    DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=1 -o Acquire::http::Timeout=20 \
      install --no-install-recommends -y openssh-server; \
    rm -f "$policy" /etc/ssh/ssh_host_*_key /etc/ssh/ssh_host_*_key.pub; \
    if [ -e "$saved_policy/original" ] || [ -L "$saved_policy/original" ]; then \
      mv "$saved_policy/original" "$policy"; \
    fi; \
    rmdir "$saved_policy"; \
    rm -rf /var/lib/apt/lists/*
