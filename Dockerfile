FROM docker.io/library/rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/main.rs && cargo fetch --locked
COPY src/ src/
COPY web/ web/
RUN cargo build --release --locked

FROM docker.io/library/debian:trixie-slim AS gateway
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl unzip
WORKDIR /tmp
RUN curl --proto '=https' -fsSL --retry 3 -o ibc.zip https://github.com/IbcAlpha/IBC/releases/download/3.24.2/IBCLinux-3.24.2.zip \
    && echo 'cc097ca1dfa75413a5fbe02e4743050af15f3308eb6a97c769b3cff9850c80c5  ibc.zip' | sha256sum -c - \
    && unzip -q ibc.zip IBC.jar LICENSE.txt version scripts/ibcstart.sh -d /opt/ibc
ARG TARGETARCH
RUN set -eu; case "$TARGETARCH" in \
      amd64) arch=x64; sha=b7f31284128e67fdd2a1b7e70a495e9dc7e3b7a842ea9b6ee9c94b6bf9ba3aec ;; \
      arm64) arch=arm; sha=83a579dc51ee74a142a781576c443ae338870b291e0847122b99f35847c310e9 ;; \
      *) exit 1 ;; \
    esac; \
    curl --proto '=https' -fsSL --retry 3 -o gateway.sh "https://download2.interactivebrokers.com/installers/ibgateway/latest-standalone/ibgateway-latest-standalone-linux-$arch.sh"; \
    echo "$sha  gateway.sh" | sha256sum -c -; \
    dest=/opt/Jts/ibgateway/standalone; \
    sh gateway.sh -q -dir "$dest"; \
    test -x "$dest/jre/bin/java"; \
    mv "$dest/ibgateway" "$dest/ibgateway1"; \
    chmod -R a+rX /opt/Jts /opt/ibc

FROM docker.io/library/debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates tini tzdata xvfb xauth x11vnc fonts-dejavu-core \
    libxtst6 libgtk-3-0t64 libasound2t64 libnss3 libgbm1 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=gateway /opt/ /opt/
COPY gateway.sh /opt/gateway.sh
COPY --from=build /src/target/release/ibkr /usr/local/bin/ibkr
WORKDIR /data
USER 1000:1000
ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/usr/local/bin/ibkr"]
