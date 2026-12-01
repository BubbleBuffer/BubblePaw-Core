# The image every live benchmark run starts from: the agents' tools and nothing of the host.
# Built on docker01 (the runner uploads this directory as the build context). The bubblepaw
# binary is not in it: the runner copies the Linux binary under test in per run.
# glibc: trixie has 2.41, ubuntu-latest (where bench-build builds the binary) has 2.39.
FROM node:22-trixie-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends bash git ripgrep fd-find python3 ca-certificates curl findutils util-linux \
 && rm -rf /var/lib/apt/lists/* \
 && ln -s /usr/bin/fdfind /usr/local/bin/fd

# pi needs Node 22.19 or newer; bun runs the tasks' own `bun test`.
RUN node -e 'const [a,b]=process.versions.node.split(".").map(Number); if (a<22||(a===22&&b<19)) process.exit(1)' \
 && npm install -g @earendil-works/pi-coding-agent@1.6.1 bun@1.3.14 \
 && npm cache clean --force

RUN userdel -r node \
 && useradd -m -u 1000 -s /bin/bash bench \
 && mkdir /work /bench \
 && chown bench:bench /work /bench

COPY bench-entry.sh /usr/local/bin/bench-entry
RUN sed -i 's/\r$//' /usr/local/bin/bench-entry && chmod 755 /usr/local/bin/bench-entry

ENV HOME=/home/bench
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/bench-entry"]
