# Fleet in one container: no window, no systemd, no Orca. README.md beside this file says how to run it.
# The base is what a sibling project builds its hosted workspaces from: Ubuntu 22.04 with node, bun and git.
ARG SANDBOX_BASE=docker.io/cloudflare/sandbox:0.8.11
# Our way of working comes in from outside this folder: `up` hands it in by this name. Without it this stage is empty, the box plain.
FROM scratch AS way
# A release folder scripts/package-release wrote (`up --release`), instead of the public one. Empty without it.
FROM scratch AS release
FROM ${SANDBOX_BASE}
USER root

# Git from its own archive: landing a lane needs 2.41 or newer, and Ubuntu 22.04 has 2.34. That archive drops old
# versions, so GIT_DAY, as 20261229T000000Z, takes it as it was that day. Ubuntu's own packages keep their version and get only fixes.
ARG GIT_DAY=
RUN mkdir -p /etc/apt/keyrings \
 && curl -fsSL --retry 5 'https://keyserver.ubuntu.com/pks/lookup?op=get&search=0xF911AB184317630C59970973E363C90F8F1B6217' -o /etc/apt/keyrings/git-core.asc \
 && echo "deb [signed-by=/etc/apt/keyrings/git-core.asc] https://${GIT_DAY:+snapshot.}ppa.launchpadcontent.net/git-core/ppa/ubuntu${GIT_DAY:+/$GIT_DAY} jammy main" >/etc/apt/sources.list.d/git-core.list \
 && apt-get -o Acquire::Retries=8 update && apt-get -o Acquire::Retries=8 install -y --no-install-recommends age git iptables openssh-client procps sudo tini tmux zstd && rm -rf /var/lib/apt/lists/*

# The base has Node 20, whose last release was in March 2026. npm says nothing and gives such a Node old versions of the tools below.
ARG NODE_LINE=latest-v24.x
RUN cd /tmp && a=$(dpkg --print-architecture | sed s/amd64/x64/) \
 && curl -fsSL "https://nodejs.org/dist/$NODE_LINE/SHASUMS256.txt" | grep "linux-$a.tar.gz" >node.sum && f=$(cut -d' ' -f3 node.sum) \
 && curl -fsSLO "https://nodejs.org/dist/$NODE_LINE/$f" && sha256sum -c node.sum && rm -rf /usr/local/lib/node_modules/npm \
 && tar -xzf "$f" -C /usr/local --strip-components=1 --no-same-owner --exclude='*/include' --exclude='*/share' --exclude='*.md' && rm "$f" node.sum && node --version

# The agent program: OpenCode speaks to any server with the OpenAI API and asks for no sign-in.
ARG OPENCODE_VERSION=2.5.1
RUN npm install -g "@opencode/cli@$OPENCODE_VERSION" && npm cache clean --force

ENV FLEET_ARTIFACT_ROOT=/opt/fleet/.fleet/_global/artifacts/fleet/runtime
# Everything a run writes is under /state: keep that one folder and the box comes back.
ENV HOME=/state FLEETD_KEY_FILE=/state/.fleet/_global/fleetd-front/admin-key.json LANG=C.UTF-8 LC_ALL=C.UTF-8
ENV PATH=/opt/fleet/.fleet/_global/artifacts/fleet/runtime/live/entry-points:/opt/fleet/.fleet/_global/artifacts/fleet/runtime/live/bin:$PATH

# The first process of a container has to collect every process whose parent is gone. The base's own server does not, and it runs what
# anybody asks who reaches its port 3000, as root and without a key: on a shared docker network that is every other container. It stays out.
ENTRYPOINT ["tini", "--"]

# The tools agents use, none unless named: --build-arg TOOLS="browser cv gh claude codex". `box-tool` lists them.
COPY tools /opt/box/tools
COPY box-tool /usr/local/bin/box-tool
ARG TOOLS=
RUN box-tool $TOOLS
ENV AGENT_BROWSER_EXECUTABLE_PATH=/usr/local/bin/chromium

# After the tools, so another release rebuilds none of them.
# The public release, or the folder handed in as "release", by its own installer, in a home of its own: what a run writes then holds no program.
ARG FLEET_RELEASE=latest/download
RUN --mount=type=bind,from=release,target=/release mkdir -p /opt/fleet && HOME=/opt/fleet sh -c \
      'if [ -f /release/install ]; then exec sh /release/install; fi; curl --proto "=https" --tlsv1.2 -fsSL "https://github.com/akapug/fleet/releases/$1/install" | sh' - "$FLEET_RELEASE"

COPY setup.json /opt/box/
COPY box-setup /usr/local/bin/
RUN --mount=type=bind,from=way,target=/way box-setup image

COPY fleet-box box-door box-door-key box-fence box-look box-team box-wish /usr/local/bin/
COPY box-pack.js /usr/local/bin/box-pack
# The page box-door shows of the web page an agent has open.
COPY box-door.html /usr/local/bin/
# The style that a page takes which an agent makes for a person here; the site's own words to the agent name it where no repository is linked.
COPY page.css /opt/box/
# The agents are an ordinary user, and /state is theirs. Whoever has to be root says so: docker exec -u 0. They themselves may be it for
# one command, which puts in a tool of /opt/box/tools and takes nothing else.
RUN useradd --uid 1000 --home-dir /state --no-create-home --shell /bin/bash agent && mkdir -p /state && chown -R agent: /state \
 && echo 'agent ALL=(root) NOPASSWD: /usr/local/bin/box-tool' >/etc/sudoers.d/box-tool && chmod 440 /etc/sudoers.d/box-tool
USER agent
CMD ["fleet-box"]
